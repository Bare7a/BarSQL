use std::fmt;

use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::capabilities::{self, Capabilities, DatabaseField, DefaultSchema, Location};
use crate::dialect::SqlDialect;

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub enum DriverType {
    Sqlite,
    Postgres,
    MySql,
    Turso,
    ClickHouse,
    SqlServer,
    Other(String),
    #[default]
    Unset,
}

impl DriverType {
    // In the order the connection dialog lists them.
    pub const KNOWN: [DriverType; 6] =
        [Self::Sqlite, Self::Postgres, Self::MySql, Self::SqlServer, Self::ClickHouse, Self::Turso];

    pub fn as_str(&self) -> &str {
        match self {
            Self::Sqlite => "sqlite",
            Self::Postgres => "postgres",
            Self::MySql => "mysql",
            Self::Turso => "turso",
            Self::ClickHouse => "clickhouse",
            Self::SqlServer => "sqlserver",
            Self::Other(name) => name,
            Self::Unset => "",
        }
    }

    pub fn parse(name: &str) -> Self {
        match name {
            "sqlite" => Self::Sqlite,
            "postgres" => Self::Postgres,
            "mysql" => Self::MySql,
            "turso" => Self::Turso,
            "clickhouse" => Self::ClickHouse,
            "sqlserver" | "mssql" => Self::SqlServer,
            "" => Self::Unset,
            other => Self::Other(other.to_string()),
        }
    }

    pub fn dialect(&self) -> Option<SqlDialect> {
        match self {
            Self::Sqlite | Self::Turso => Some(SqlDialect::Sqlite),
            Self::Postgres => Some(SqlDialect::Postgres),
            Self::MySql => Some(SqlDialect::MySql),
            Self::SqlServer => Some(SqlDialect::TSql),
            Self::ClickHouse => Some(SqlDialect::ClickHouse),
            Self::Other(_) | Self::Unset => None,
        }
    }

    pub fn capabilities(&self) -> &'static Capabilities {
        match self {
            Self::Sqlite => &capabilities::SQLITE,
            Self::Postgres => &capabilities::POSTGRES,
            Self::MySql => &capabilities::MYSQL,
            Self::Turso => &capabilities::TURSO,
            Self::ClickHouse => &capabilities::CLICKHOUSE,
            Self::SqlServer => &capabilities::SQL_SERVER,
            Self::Other(_) | Self::Unset => &capabilities::UNSUPPORTED,
        }
    }

    pub fn is_supported(&self) -> bool {
        self.capabilities().supported
    }
}

impl fmt::Display for DriverType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for DriverType {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for DriverType {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self::parse(&String::deserialize(deserializer)?))
    }
}

pub const SSH_AUTH_PASSWORD: &str = "password";
pub const SSH_AUTH_KEY: &str = "key";
pub const SSH_AUTH_AGENT: &str = "agent";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionConfig {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub driver: DriverType,
    #[serde(default)]
    pub color: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub folder_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub file_path: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub host: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub port: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub database: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub username: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub password: String,
    // A database reached by URL, like Turso's libsql://name-org.turso.io.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub auth_token: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ssl_mode: String,
    // A SQL Server named instance, found through the SQL Browser service instead of a port.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub instance: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub schema: String,
    // The sidebar lists every database on the server. `database` is the one the connection opens.
    #[serde(default, skip_serializing_if = "is_false")]
    pub show_all_databases: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub read_only: bool,
    // Asks before the editor runs a statement that changes data or schema, as for a production database.
    #[serde(default, skip_serializing_if = "is_false")]
    pub confirm_changes: bool,
    // Shared with AI assistants through `BarSQL --mcp`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub mcp: bool,
    // Lets those assistants change data too. Never on a read-only connection.
    #[serde(default, skip_serializing_if = "is_false")]
    pub mcp_changes: bool,
    #[serde(default)]
    pub ssh: SshConfig,
    #[serde(default, skip_serializing_if = "ExtensionsConfig::is_empty")]
    pub extensions: ExtensionsConfig,
    #[serde(default, skip_serializing_if = "SchemaFilter::is_empty")]
    pub schema_filter: SchemaFilter,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

// Case-insensitive regexes for the schemas and tables the tree lists; exclude wins.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SchemaFilter {
    #[serde(default, skip_serializing_if = "is_false")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub include: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub exclude: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tables_include: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tables_exclude: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl SchemaFilter {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    fn normalize(&mut self) {
        for text in [&mut self.include, &mut self.exclude, &mut self.tables_include, &mut self.tables_exclude] {
            if text.trim().is_empty() {
                text.clear();
            }
        }
    }

    // A pattern that doesn't compile keeps everything; the dialog won't switch one on.
    pub fn matcher(&self) -> SchemaMatcher {
        let compiled = |text: &str| if self.enabled { pattern(text).ok().flatten() } else { None };
        SchemaMatcher {
            filter: Some(self.clone()),
            include: compiled(&self.include),
            exclude: compiled(&self.exclude),
            tables_include: compiled(&self.tables_include),
            tables_exclude: compiled(&self.tables_exclude),
        }
    }

    // The last line of the regex crate's message, which draws the pattern above it.
    pub fn pattern_error(text: &str) -> Option<String> {
        let error = pattern(text).err()?.to_string();
        Some(error.lines().last().unwrap_or_default().trim_start_matches("error: ").to_string())
    }
}

// Spaces count in a regex, so only a blank pattern is none.
fn pattern(text: &str) -> Result<Option<Regex>, regex::Error> {
    if text.trim().is_empty() {
        return Ok(None);
    }
    RegexBuilder::new(text).case_insensitive(true).build().map(Some)
}

#[derive(Default)]
pub struct SchemaMatcher {
    filter: Option<SchemaFilter>,
    include: Option<Regex>,
    exclude: Option<Regex>,
    tables_include: Option<Regex>,
    tables_exclude: Option<Regex>,
}

impl SchemaMatcher {
    // Recompiles only for another filter, and says whether it did.
    pub fn set(&mut self, filter: Option<&SchemaFilter>) -> bool {
        if self.filter.as_ref() == filter {
            return false;
        }
        *self = filter.map(SchemaFilter::matcher).unwrap_or_default();
        true
    }

    pub fn keeps(&self, name: &str) -> bool {
        self.include.as_ref().is_none_or(|r| r.is_match(name))
            && self.exclude.as_ref().is_none_or(|r| !r.is_match(name))
    }

    pub fn keeps_table(&self, name: &str) -> bool {
        self.tables_include.as_ref().is_none_or(|r| r.is_match(name))
            && self.tables_exclude.as_ref().is_none_or(|r| !r.is_match(name))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SshConfig {
    #[serde(default, skip_serializing_if = "is_false")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub host: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub port: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub username: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub auth: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub password: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub key_path: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub passphrase: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub known_hosts: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub ignore_host_key: bool,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

// Loaded in order when the connection opens. Switching it off keeps the list.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionsConfig {
    #[serde(default, skip_serializing_if = "is_false")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<ExtensionFile>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionFile {
    #[serde(default)]
    pub path: String,
    // Empty, SQLite goes by the file's name.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub entry_point: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl ConnectionConfig {
    pub fn normalize(&mut self) {
        trim_in_place(&mut self.name);
        trim_in_place(&mut self.file_path);
        trim_in_place(&mut self.host);
        trim_in_place(&mut self.database);
        trim_in_place(&mut self.username);
        trim_in_place(&mut self.ssl_mode);
        trim_in_place(&mut self.schema);
        trim_in_place(&mut self.url);
        trim_in_place(&mut self.auth_token);
        trim_in_place(&mut self.instance);
        self.take_url_token();
        self.ssh.normalize();
        self.extensions.normalize();
        self.schema_filter.normalize();
    }

    // Turso's dashboard hands out URLs with `?authToken=…`. The token goes in its own field, so the URL can be
    // shown without it.
    fn take_url_token(&mut self) {
        let (url, Some(token)) = crate::conn_url::split_token(&self.url) else { return };
        if self.auth_token.is_empty() {
            self.auth_token = token;
        }
        self.url = url;
    }

    pub fn validate(&self) -> Result<(), String> {
        self.check().map_err(|error| error.to_string())
    }

    // What validate reports, as a value the UI can word in its own language.
    pub fn check(&self) -> Result<(), ConfigError> {
        let caps = self.driver.capabilities();
        if !caps.supported {
            return Err(match self.driver {
                DriverType::Other(_) | DriverType::Unset => ConfigError::UnsupportedDriver(self.driver.clone()),
                DriverType::Sqlite
                | DriverType::Postgres
                | DriverType::MySql
                | DriverType::Turso
                | DriverType::ClickHouse
                | DriverType::SqlServer => ConfigError::NotInThisBuild(self.driver.clone()),
            });
        }
        match caps.location {
            Location::LocalFile => require(&self.file_path, ConfigError::FilePathRequired)?,
            Location::Url => {
                require(&self.url, ConfigError::UrlRequired)?;
                let lower = self.url.to_ascii_lowercase();
                if !URL_SCHEMES.iter().any(|scheme| lower.len() > scheme.len() && lower.starts_with(scheme)) {
                    return Err(ConfigError::UrlScheme);
                }
            }
            Location::Network => {
                require(&self.host, ConfigError::HostRequired)?;
                if caps.database == DatabaseField::Required {
                    require(&self.database, ConfigError::DatabaseRequired(self.driver.clone()))?;
                }
                if self.shows_all_databases() {
                    require(&self.default_database(), ConfigError::DatabaseRequired(self.driver.clone()))?;
                }
                require(&self.username, ConfigError::UsernameRequired)?;
            }
        }
        if caps.ssh_tunnel {
            return self.ssh.check();
        }
        Ok(())
    }

    pub fn dialect(&self) -> Result<SqlDialect, String> {
        self.driver.dialect().ok_or_else(|| format!("unsupported driver: {}", self.driver))
    }

    pub fn default_browse_schema(&self) -> String {
        if !self.schema.is_empty() {
            return self.schema.clone();
        }
        let caps = self.driver.capabilities();
        match caps.default_schema {
            DefaultSchema::Named(name) => name.into(),
            DefaultSchema::Database if self.database.is_empty() => caps.default_database.into(),
            DefaultSchema::Database => self.database.clone(),
        }
    }

    pub fn active_extensions(&self) -> impl Iterator<Item = &ExtensionFile> {
        let on = self.extensions.enabled && self.driver.capabilities().extensions;
        let files: &[ExtensionFile] = if on { &self.extensions.files } else { &[] };
        files.iter()
    }

    // A save between two configs that connect alike keeps an open connection.
    pub fn connects_like(&self, other: &ConnectionConfig) -> bool {
        let (mut this, mut other) = (self.clone(), other.clone());
        this.normalize();
        other.normalize();
        this.fingerprint() == other.fingerprint()
    }

    // Hashed so passwords never show up in plain text wherever the fingerprint is kept.
    pub fn fingerprint(&self) -> String {
        let ssh = &self.ssh;
        let raw = format!(
            "{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
            self.driver,
            self.host,
            self.port,
            self.database,
            self.username,
            self.password,
            self.ssl_mode,
            self.file_path,
            self.schema,
            self.read_only,
            ssh.enabled,
            ssh.host,
            ssh.port,
            ssh.username,
            ssh.auth,
            ssh.password,
            ssh.key_path,
            ssh.passphrase,
            ssh.known_hosts,
            ssh.ignore_host_key,
        );
        // Appended only when set, so connections from before these fields keep their fingerprints.
        let mut raw = raw;
        for (label, value) in [("url", &self.url), ("authToken", &self.auth_token), ("instance", &self.instance)] {
            if !value.is_empty() {
                raw.push_str(&format!("|{label}={value}"));
            }
        }
        for file in self.active_extensions() {
            raw.push_str(&format!("|extension={}", file.path));
            if !file.entry_point.is_empty() {
                raw.push_str(&format!("|entryPoint={}", file.entry_point));
            }
        }
        hex::encode(Sha256::digest(raw.as_bytes()))
    }
}

impl SshConfig {
    fn normalize(&mut self) {
        trim_in_place(&mut self.host);
        trim_in_place(&mut self.username);
        trim_in_place(&mut self.key_path);
        trim_in_place(&mut self.known_hosts);
        // Defaults only once the tunnel is on, so direct connections keep an empty block.
        if !self.enabled {
            return;
        }
        if self.port == 0 {
            self.port = 22;
        }
        if self.auth.is_empty() {
            self.auth = SSH_AUTH_KEY.into();
        }
    }

    fn check(&self) -> Result<(), ConfigError> {
        if !self.enabled {
            return Ok(());
        }
        require(&self.host, ConfigError::SshHostRequired)?;
        require(&self.username, ConfigError::SshUsernameRequired)?;
        if !(0..=65535).contains(&self.port) {
            return Err(ConfigError::SshPortRange);
        }
        match self.auth.as_str() {
            SSH_AUTH_KEY | "" => require(&self.key_path, ConfigError::SshKeyRequired),
            SSH_AUTH_PASSWORD | SSH_AUTH_AGENT => Ok(()),
            other => Err(ConfigError::SshAuthMethod(other.to_string())),
        }
    }
}

impl ExtensionsConfig {
    fn is_empty(&self) -> bool {
        !self.enabled && self.files.is_empty() && self.extra.is_empty()
    }

    fn normalize(&mut self) {
        for file in &mut self.files {
            trim_in_place(&mut file.path);
            trim_in_place(&mut file.entry_point);
        }
        self.files.retain(|file| !file.path.is_empty());
    }
}

// Folder and file name, split on either separator, since a data folder can move between operating systems.
pub fn path_parts(path: &str) -> (&str, &str) {
    path.rsplit_once(['/', '\\']).unwrap_or(("", path))
}

// SQL Server's `host\INSTANCE`, as its own tools write it. The Instance field wins over the host's.
pub fn named_instance<'a>(host: &'a str, instance: &'a str) -> (&'a str, &'a str) {
    let (host, named) = host.split_once('\\').unwrap_or((host, ""));
    (host, if instance.is_empty() { named } else { instance })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    UnsupportedDriver(DriverType),
    NotInThisBuild(DriverType),
    FilePathRequired,
    UrlRequired,
    UrlScheme,
    HostRequired,
    DatabaseRequired(DriverType),
    UsernameRequired,
    SshHostRequired,
    SshUsernameRequired,
    SshPortRange,
    SshKeyRequired,
    SshAuthMethod(String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedDriver(driver) => write!(f, "unsupported driver: {driver}"),
            Self::NotInThisBuild(driver) => write!(f, "{driver} is not available in this build"),
            Self::FilePathRequired => f.write_str("SQLite database file path is required"),
            Self::UrlRequired => f.write_str("database URL is required"),
            Self::UrlScheme => {
                f.write_str("database URL must start with libsql://, https://, http://, wss:// or ws://")
            }
            Self::HostRequired => f.write_str("host is required"),
            Self::DatabaseRequired(DriverType::Postgres) => {
                f.write_str("database name is required (e.g. blog - not the username \"postgres\")")
            }
            Self::DatabaseRequired(_) => f.write_str("database name is required"),
            Self::UsernameRequired => f.write_str("username is required"),
            Self::SshHostRequired => f.write_str("SSH host is required"),
            Self::SshUsernameRequired => f.write_str("SSH username is required"),
            Self::SshPortRange => f.write_str("SSH port must be between 1 and 65535"),
            Self::SshKeyRequired => f.write_str("SSH private key file is required"),
            Self::SshAuthMethod(method) => write!(f, "unsupported SSH authentication method: {method}"),
        }
    }
}

const URL_SCHEMES: [&str; 5] = ["libsql://", "https://", "http://", "wss://", "ws://"];

fn require(value: &str, error: ConfigError) -> Result<(), ConfigError> {
    if value.is_empty() { Err(error) } else { Ok(()) }
}

fn trim_in_place(value: &mut String) {
    let trimmed = value.trim();
    if trimmed.len() != value.len() {
        *value = trimmed.to_string();
    }
}

fn is_zero(v: &i64) -> bool {
    *v == 0
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pg() -> ConnectionConfig {
        ConnectionConfig {
            driver: DriverType::Postgres,
            host: "db.internal".into(),
            database: "app".into(),
            username: "postgres".into(),
            ..Default::default()
        }
    }

    #[test]
    fn default_browse_schema_per_driver() {
        let cases = [
            (ConnectionConfig { driver: DriverType::Postgres, schema: "app".into(), ..Default::default() }, "app"),
            (ConnectionConfig { driver: DriverType::Postgres, ..Default::default() }, "public"),
            (ConnectionConfig { driver: DriverType::MySql, database: "shop".into(), ..Default::default() }, "shop"),
            (ConnectionConfig { driver: DriverType::Sqlite, ..Default::default() }, "main"),
        ];
        for (cfg, want) in cases {
            assert_eq!(cfg.default_browse_schema(), want, "{}", cfg.driver);
        }
    }

    #[test]
    fn normalize_trims_everything_but_the_password() {
        let mut cfg = ConnectionConfig {
            name: "  prod ".into(),
            file_path: " ./data.db ".into(),
            host: " localhost\n".into(),
            database: "\tshop ".into(),
            username: " admin ".into(),
            ssl_mode: " require ".into(),
            schema: " public ".into(),
            password: " secret ".into(),
            ..Default::default()
        };
        cfg.normalize();
        assert_eq!(
            [&cfg.name, &cfg.file_path, &cfg.host, &cfg.database, &cfg.username, &cfg.ssl_mode, &cfg.schema],
            ["prod", "./data.db", "localhost", "shop", "admin", "require", "public"]
        );
        assert_eq!(cfg.password, " secret ");
    }

    #[test]
    fn validate_connection_config() {
        let cfg = |driver: DriverType, file: &str, host: &str, db: &str, user: &str| ConnectionConfig {
            driver,
            file_path: file.into(),
            host: host.into(),
            database: db.into(),
            username: user.into(),
            ..Default::default()
        };
        let cases = [
            ("sqlite ok", cfg(DriverType::Sqlite, "x.db", "", "", ""), ""),
            ("sqlite missing file", cfg(DriverType::Sqlite, "", "", "", ""), "file path"),
            ("postgres ok", cfg(DriverType::Postgres, "", "h", "d", "u"), ""),
            ("postgres missing host", cfg(DriverType::Postgres, "", "", "d", "u"), "host"),
            ("postgres missing db", cfg(DriverType::Postgres, "", "h", "", "u"), "database"),
            ("postgres missing user", cfg(DriverType::Postgres, "", "h", "d", ""), "username"),
            ("mysql ok", cfg(DriverType::MySql, "", "h", "d", "u"), ""),
            ("mysql missing host", cfg(DriverType::MySql, "", "", "d", "u"), "host"),
            ("unknown driver", cfg(DriverType::parse("oracle"), "", "", "", ""), "unsupported"),
            ("unset driver", cfg(DriverType::Unset, "", "h", "d", "u"), "unsupported"),
        ];
        for (name, cfg, want) in cases {
            match (cfg.validate(), want) {
                (Ok(()), "") => {}
                (Err(err), want) if !want.is_empty() && err.contains(want) => {}
                (got, want) => panic!("{name}: got {got:?}, want {want:?}"),
            }
        }
    }

    #[test]
    fn check_names_the_problem_that_validate_words() {
        let cases = [
            (ConnectionConfig { host: String::new(), ..pg() }, ConfigError::HostRequired, "host is required"),
            (
                ConnectionConfig { database: String::new(), ..pg() },
                ConfigError::DatabaseRequired(DriverType::Postgres),
                "database name is required (e.g. blog - not the username \"postgres\")",
            ),
            (
                ConnectionConfig { username: String::new(), ..pg() },
                ConfigError::UsernameRequired,
                "username is required",
            ),
            (
                ConnectionConfig { driver: DriverType::Turso, url: "ftp://db".into(), ..Default::default() },
                ConfigError::UrlScheme,
                "database URL must start with libsql://, https://, http://, wss:// or ws://",
            ),
            (
                ConnectionConfig {
                    ssh: SshConfig { enabled: true, username: "u".into(), ..Default::default() },
                    ..pg()
                },
                ConfigError::SshHostRequired,
                "SSH host is required",
            ),
        ];
        for (cfg, error, message) in cases {
            assert_eq!(cfg.check(), Err(error));
            assert_eq!(cfg.validate(), Err(message.to_string()));
        }
    }

    #[test]
    fn fingerprint_changes_with_every_relevant_field() {
        let base = ConnectionConfig {
            id: "id-1".into(),
            driver: DriverType::Postgres,
            host: "h".into(),
            port: 5432,
            database: "d".into(),
            username: "u".into(),
            password: "p".into(),
            ssl_mode: "require".into(),
            schema: "s".into(),
            ..Default::default()
        };
        let base_fp = base.fingerprint();
        let cosmetic = ConnectionConfig {
            name: "different name".into(),
            color: "#ff0000".into(),
            folder_id: "f-1".into(),
            ..base.clone()
        };
        assert_eq!(cosmetic.fingerprint(), base_fp, "cosmetic fields must not force a reconnect");

        type Mutation = (&'static str, fn(&mut ConnectionConfig));
        let mutations: [Mutation; 12] = [
            ("url", |c| c.url = "libsql://db.turso.io".into()),
            ("authToken", |c| c.auth_token = "t".into()),
            ("driver", |c| c.driver = DriverType::MySql),
            ("host", |c| c.host = "h2".into()),
            ("port", |c| c.port = 5433),
            ("database", |c| c.database = "d2".into()),
            ("username", |c| c.username = "u2".into()),
            ("password", |c| c.password = "p2".into()),
            ("sslMode", |c| c.ssl_mode = "disable".into()),
            ("filePath", |c| c.file_path = "x.db".into()),
            ("schema", |c| c.schema = "s2".into()),
            ("readOnly", |c| c.read_only = true),
        ];
        for (name, mutate) in mutations {
            let mut cfg = base.clone();
            mutate(&mut cfg);
            assert_ne!(cfg.fingerprint(), base_fp, "{name}");
        }
    }

    #[test]
    fn whitespace_and_cosmetic_fields_dont_change_how_it_connects() {
        let renamed = ConnectionConfig { name: "renamed".into(), host: " db.internal ".into(), ..pg() };
        assert!(pg().connects_like(&renamed));
        assert!(!pg().connects_like(&ConnectionConfig { host: "other".into(), ..pg() }));
    }

    #[test]
    fn normalize_ssh_trims_and_defaults() {
        let mut cfg = pg();
        cfg.ssh = SshConfig {
            enabled: true,
            host: "  bastion.example.com  ".into(),
            username: "  deploy ".into(),
            key_path: "  ~/.ssh/id_ed25519 ".into(),
            known_hosts: " ~/.ssh/known_hosts ".into(),
            ..Default::default()
        };
        cfg.normalize();
        assert_eq!(cfg.ssh.host, "bastion.example.com");
        assert_eq!(cfg.ssh.username, "deploy");
        assert_eq!(cfg.ssh.key_path, "~/.ssh/id_ed25519");
        assert_eq!(cfg.ssh.known_hosts, "~/.ssh/known_hosts");
        assert_eq!(cfg.ssh.port, 22);
        assert_eq!(cfg.ssh.auth, SSH_AUTH_KEY);

        let mut explicit = pg();
        explicit.ssh = SshConfig {
            enabled: true,
            host: "b".into(),
            username: "u".into(),
            port: 2222,
            auth: SSH_AUTH_AGENT.into(),
            ..Default::default()
        };
        explicit.normalize();
        assert_eq!((explicit.ssh.port, explicit.ssh.auth.as_str()), (2222, SSH_AUTH_AGENT));

        let mut disabled = pg();
        disabled.normalize();
        assert_eq!(disabled.ssh, SshConfig::default(), "a direct connection keeps an empty SSH block");
    }

    #[test]
    fn validate_ssh_config() {
        let ssh = |enabled: bool, host: &str, user: &str, auth: &str, key: &str, port: i64| SshConfig {
            enabled,
            host: host.into(),
            username: user.into(),
            auth: auth.into(),
            key_path: key.into(),
            port,
            ..Default::default()
        };
        let cases = [
            ("disabled ignores empty fields", SshConfig::default(), ""),
            ("disabled ignores invalid fields", ssh(false, "", "", "", "", 99999), ""),
            ("key auth is complete", ssh(true, "b", "u", SSH_AUTH_KEY, "/k", 0), ""),
            ("agent auth needs no key", ssh(true, "b", "u", SSH_AUTH_AGENT, "", 0), ""),
            ("password auth needs no key", ssh(true, "b", "u", SSH_AUTH_PASSWORD, "", 0), ""),
            ("missing host", ssh(true, "", "u", SSH_AUTH_AGENT, "", 0), "SSH host is required"),
            ("missing user", ssh(true, "b", "", SSH_AUTH_AGENT, "", 0), "SSH username is required"),
            ("missing key", ssh(true, "b", "u", SSH_AUTH_KEY, "", 0), "private key file is required"),
            ("empty auth defaults to key", ssh(true, "b", "u", "", "", 0), "private key file is required"),
            ("bad port", ssh(true, "b", "u", SSH_AUTH_AGENT, "", 70000), "between 1 and 65535"),
            ("bad method", ssh(true, "b", "u", "telepathy", "", 0), "unsupported SSH authentication"),
        ];
        for (name, ssh, want) in cases {
            let cfg = ConnectionConfig { ssh, ..pg() };
            match (cfg.validate(), want) {
                (Ok(()), "") => {}
                (Err(err), want) if !want.is_empty() && err.contains(want) => {}
                (got, want) => panic!("{name}: got {got:?}, want {want:?}"),
            }
        }
        let sqlite = ConnectionConfig {
            driver: DriverType::Sqlite,
            file_path: "/tmp/app.db".into(),
            ssh: SshConfig { enabled: true, ..Default::default() },
            ..Default::default()
        };
        assert_eq!(sqlite.validate(), Ok(()), "SQLite ignores leftover SSH settings");
    }

    #[test]
    fn fingerprint_covers_ssh_fields() {
        let mut base = pg();
        base.ssh = SshConfig {
            enabled: true,
            host: "bastion".into(),
            port: 22,
            username: "deploy".into(),
            auth: SSH_AUTH_KEY.into(),
            key_path: "/keys/id".into(),
            passphrase: "pp".into(),
            known_hosts: "/kh".into(),
            password: "pw".into(),
            ..Default::default()
        };
        let base_fp = base.fingerprint();
        assert_eq!(base.fingerprint(), base_fp);
        type Mutation = (&'static str, fn(&mut SshConfig));
        let mutations: [Mutation; 10] = [
            ("enabled", |s| s.enabled = false),
            ("host", |s| s.host = "other".into()),
            ("port", |s| s.port = 2222),
            ("username", |s| s.username = "root".into()),
            ("auth", |s| s.auth = SSH_AUTH_AGENT.into()),
            ("password", |s| s.password = "other".into()),
            ("keyPath", |s| s.key_path = "/keys/other".into()),
            ("passphrase", |s| s.passphrase = "other".into()),
            ("knownHosts", |s| s.known_hosts = "/other".into()),
            ("ignoreHostKey", |s| s.ignore_host_key = true),
        ];
        for (name, mutate) in mutations {
            let mut cfg = base.clone();
            mutate(&mut cfg.ssh);
            assert_ne!(cfg.fingerprint(), base_fp, "SSH {name}");
        }
    }

    fn sqlite_with(enabled: bool, paths: &[&str]) -> ConnectionConfig {
        let files = paths.iter().map(|path| ExtensionFile { path: path.to_string(), ..Default::default() }).collect();
        ConnectionConfig {
            driver: DriverType::Sqlite,
            file_path: "app.db".into(),
            extensions: ExtensionsConfig { enabled, files, ..Default::default() },
            ..Default::default()
        }
    }

    fn active_paths(cfg: &ConnectionConfig) -> Vec<&str> {
        cfg.active_extensions().map(|file| file.path.as_str()).collect()
    }

    #[test]
    fn extensions_stay_out_of_the_file_until_set() {
        let plain = sqlite_with(false, &[]);
        assert!(serde_json::to_value(&plain).unwrap().get("extensions").is_none());
        let json = r#"{"driver":"sqlite","extensions":{"enabled":true,"files":[{"path":"/x/crsqlite.dylib"}]}}"#;
        let cfg: ConnectionConfig = serde_json::from_str(json).unwrap();
        assert_eq!(active_paths(&cfg), ["/x/crsqlite.dylib"]);
        assert_eq!(
            serde_json::to_value(&cfg).unwrap()["extensions"],
            serde_json::json!({ "enabled": true, "files": [{ "path": "/x/crsqlite.dylib" }] })
        );
    }

    #[test]
    fn only_a_switched_on_list_loads_and_only_on_sqlite() {
        let mut cfg = sqlite_with(true, &[" /x/crsqlite.dylib ", "  "]);
        cfg.normalize();
        assert_eq!(active_paths(&cfg), ["/x/crsqlite.dylib"], "trimmed, blanks dropped");
        let off = sqlite_with(false, &["/x/crsqlite.dylib"]);
        assert_eq!((off.active_extensions().count(), off.extensions.files.len()), (0, 1), "off keeps the list");
        let postgres = ConnectionConfig { driver: DriverType::Postgres, ..cfg };
        assert_eq!(postgres.active_extensions().count(), 0);
    }

    #[test]
    fn fingerprint_covers_the_extensions_that_load() {
        let base_fp = sqlite_with(false, &[]).fingerprint();
        assert_eq!(sqlite_with(false, &["/x/crsqlite.dylib"]).fingerprint(), base_fp, "a list that's off");
        let on = sqlite_with(true, &["/x/crsqlite.dylib"]).fingerprint();
        assert_ne!(on, base_fp);
        assert_ne!(sqlite_with(true, &["/x/crsqlite.dylib", "/x/vec0.dylib"]).fingerprint(), on);
    }

    #[test]
    fn an_entry_point_is_saved_trimmed_and_reconnects() {
        let mut cfg = sqlite_with(true, &["/x/libsqlitecompress.dylib"]);
        let without = cfg.clone();
        cfg.extensions.files[0].entry_point = "  ".into();
        assert!(cfg.connects_like(&without), "a blank one is none");
        cfg.extensions.files[0].entry_point = " sqlite3_compress_init ".into();
        assert!(!cfg.connects_like(&without));
        cfg.normalize();
        let saved = serde_json::to_value(&cfg).unwrap();
        assert_eq!(
            saved["extensions"]["files"],
            serde_json::json!([{ "path": "/x/libsqlitecompress.dylib", "entryPoint": "sqlite3_compress_init" }])
        );
        assert_eq!(serde_json::from_value::<ConnectionConfig>(saved).unwrap(), cfg);
    }

    #[test]
    fn drivers_round_trip_their_ids() {
        for driver in DriverType::KNOWN {
            assert_eq!(DriverType::parse(driver.as_str()), driver);
            assert!(driver.dialect().is_some(), "{driver}");
        }
        assert_eq!(DriverType::parse("mssql"), DriverType::SqlServer);
        assert_eq!(DriverType::Turso.dialect(), Some(SqlDialect::Sqlite));
        assert_eq!(DriverType::Unset.dialect(), None);
        assert!(!DriverType::parse("oracle").is_supported());
    }

    #[test]
    fn drivers_this_build_lacks_are_rejected() {
        for driver in DriverType::KNOWN.into_iter().filter(|d| !d.is_supported()) {
            let cfg = ConnectionConfig { driver: driver.clone(), ..pg() };
            assert_eq!(cfg.validate(), Err(format!("{driver} is not available in this build")));
        }
    }

    #[test]
    fn driver_round_trips_unknown_names() {
        let cfg: ConnectionConfig = serde_json::from_str(r#"{"driver":"oracle","ssh":{}}"#).unwrap();
        assert_eq!(cfg.driver, DriverType::Other("oracle".into()));
        assert_eq!(serde_json::to_value(&cfg).unwrap()["driver"], "oracle");
        assert_eq!(cfg.validate(), Err("unsupported driver: oracle".into()));
    }

    #[test]
    fn a_url_token_moves_to_its_own_field() {
        let mut cfg = ConnectionConfig {
            driver: DriverType::Turso,
            url: " libsql://db-org.turso.io?authToken=abc.def&tls=1 ".into(),
            ..Default::default()
        };
        cfg.normalize();
        assert_eq!((cfg.url.as_str(), cfg.auth_token.as_str()), ("libsql://db-org.turso.io?tls=1", "abc.def"));
        let mut kept = ConnectionConfig { url: "https://x?authToken=new".into(), auth_token: "old".into(), ..cfg };
        kept.normalize();
        assert_eq!((kept.url.as_str(), kept.auth_token.as_str()), ("https://x", "old"), "a typed token wins");
    }

    #[test]
    fn fingerprints_without_urls_are_unchanged() {
        let cfg = ConnectionConfig { driver: DriverType::Postgres, host: "h".into(), ..Default::default() };
        // The fingerprint before url and authToken existed.
        assert_eq!(cfg.fingerprint(), hex::encode(Sha256::digest(b"postgres|h|0|||||||false|false||0|||||||false")));
    }

    fn matcher(enabled: bool, include: &str, exclude: &str) -> SchemaMatcher {
        SchemaFilter { enabled, include: include.into(), exclude: exclude.into(), ..Default::default() }.matcher()
    }

    #[test]
    fn a_schema_filter_keeps_what_include_finds_unless_exclude_does() {
        let filter = matcher(true, "^app|sales", "_old$");
        assert!(filter.keeps("App_core"));
        assert!(filter.keeps("eu_sales"));
        assert!(!filter.keeps("app_old"));
        assert!(!filter.keeps("public"));
    }

    #[test]
    fn the_schema_filters_example_is_an_or() {
        let filter = matcher(true, r"^test.*|-\d$", "");
        assert!(filter.keeps("Test_orders"));
        assert!(filter.keeps("shop-2"));
        assert!(!filter.keeps("shop-v"));
        assert!(!filter.keeps("my_test"));
    }

    #[test]
    fn a_blank_include_keeps_all_and_a_filter_off_ignores_its_patterns() {
        assert!(matcher(true, "", "^pg_").keeps("public"));
        assert!(matcher(true, "  ", "^pg_").keeps("public"));
        assert!(!matcher(true, "", "^pg_").keeps("PG_toast"));
        assert!(matcher(false, "^app", "^pg_").keeps("pg_toast"));
    }

    #[test]
    fn table_patterns_filter_tables_apart_from_schemas() {
        let filter = SchemaFilter {
            enabled: true,
            tables_include: "^app_".into(),
            tables_exclude: "_old$".into(),
            ..Default::default()
        }
        .matcher();
        assert!(filter.keeps("main"), "schemas are untouched");
        assert!(filter.keeps_table("App_users"));
        assert!(!filter.keeps_table("app_users_old"));
        assert!(!filter.keeps_table("sqlite_sequence"));
        let off = SchemaFilter { tables_exclude: "^x".into(), ..Default::default() }.matcher();
        assert!(off.keeps_table("x1"), "a filter that is off ignores its patterns");
        let json = r#"{"driver":"postgres","schemaFilter":{"enabled":true,"tablesInclude":"^a"}}"#;
        let cfg: ConnectionConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.schema_filter.tables_include, "^a");
        assert!(serde_json::to_string(&cfg).unwrap().contains("tablesInclude"));
    }

    #[test]
    fn a_broken_pattern_says_why_and_keeps_everything() {
        assert_eq!(SchemaFilter::pattern_error("(").as_deref(), Some("unclosed group"));
        assert_eq!(SchemaFilter::pattern_error("^app"), None);
        assert!(matcher(true, "(", "[").keeps("public"));
    }

    #[test]
    fn spaces_count_in_a_schema_pattern() {
        let trailing = matcher(true, "", " $");
        assert!(trailing.keeps("public"));
        assert!(!trailing.keeps("archive "));
        assert_eq!(SchemaFilter::pattern_error(r"prod\ "), None);
        let filter = SchemaFilter { include: "  ".into(), exclude: " $".into(), ..Default::default() };
        let mut cfg = ConnectionConfig { schema_filter: filter, ..pg() };
        cfg.normalize();
        assert_eq!((cfg.schema_filter.include.as_str(), cfg.schema_filter.exclude.as_str()), ("", " $"));
    }

    #[test]
    fn a_matcher_compiles_again_only_for_another_filter() {
        let mut matcher = SchemaMatcher::default();
        let filter = SchemaFilter { enabled: true, exclude: "^pg_".into(), ..Default::default() };
        assert!(matcher.set(Some(&filter)));
        assert!(!matcher.set(Some(&filter.clone())));
        assert!(!matcher.keeps("pg_toast"));
        assert!(matcher.set(None));
        assert!(matcher.keeps("pg_toast"));
    }

    #[test]
    fn the_schema_filter_stays_out_of_the_file_until_set_and_keeps_unknown_fields() {
        assert!(serde_json::to_value(pg()).unwrap().get("schemaFilter").is_none());
        let json = r#"{"driver":"postgres","schemaFilter":{"enabled":true,"exclude":"^pg_","later":1}}"#;
        let cfg: ConnectionConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.schema_filter.enabled && cfg.schema_filter.exclude == "^pg_");
        assert_eq!(
            serde_json::to_value(&cfg).unwrap()["schemaFilter"],
            serde_json::json!({ "enabled": true, "exclude": "^pg_", "later": 1 })
        );
    }
}
