use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::Duration;

use barsql_core::config::{SSH_AUTH_AGENT, SSH_AUTH_KEY, SSH_AUTH_PASSWORD};
use barsql_core::{QueryError, SshConfig};
use futures_util::future::BoxFuture;
use russh::ChannelStream;
use russh::client::{self, AuthResult, Handle, Msg};
use russh::kex;
use russh::keys::known_hosts::known_host_keys_path;
use russh::keys::{Algorithm, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate, decode_secret_key};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

const DIAL_TIMEOUT: Duration = Duration::from_secs(15);
const KEEPALIVE: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub enum SshAuth {
    Password(String),
    Key { path: PathBuf, passphrase: Option<String> },
    Agent,
}

#[derive(Debug, Clone)]
pub struct SshOptions {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth: SshAuth,
    // None means ~/.ssh/known_hosts.
    pub known_hosts: Option<PathBuf>,
    // Accepts any bastion key, leaving the hop open to interception.
    pub ignore_host_key: bool,
}

impl SshOptions {
    pub fn from_config(ssh: &SshConfig) -> Result<Self, QueryError> {
        if ssh.host.trim().is_empty() {
            return Err(tunnel_error("bastion host is required"));
        }
        if ssh.username.trim().is_empty() {
            return Err(tunnel_error("bastion username is required"));
        }
        let auth = match ssh.auth.as_str() {
            SSH_AUTH_PASSWORD => SshAuth::Password(ssh.password.clone()),
            SSH_AUTH_AGENT => SshAuth::Agent,
            SSH_AUTH_KEY | "" => {
                let path = expand_path(&ssh.key_path)?;
                if path.as_os_str().is_empty() {
                    return Err(tunnel_error("private key file is required"));
                }
                SshAuth::Key { path, passphrase: Some(ssh.passphrase.clone()).filter(|p| !p.is_empty()) }
            }
            other => return Err(tunnel_error(&format!("unknown authentication method {other:?}"))),
        };
        let known_hosts = if ssh.known_hosts.trim().is_empty() { None } else { Some(expand_path(&ssh.known_hosts)?) };
        Ok(Self {
            host: ssh.host.clone(),
            port: u16::try_from(if ssh.port == 0 { 22 } else { ssh.port })
                .map_err(|_| QueryError::message("SSH port must be between 1 and 65535"))?,
            username: ssh.username.clone(),
            auth,
            known_hosts,
            ignore_host_key: ssh.ignore_host_key,
        })
    }

    fn addr(&self) -> String {
        join_host_port(&self.host, self.port)
    }
}

pub struct SshTunnel {
    handle: Arc<Handle<HostKeyCheck>>,
}

pub struct Forward {
    pub addr: SocketAddr,
    pub failure: ForwardFailure,
    task: JoinHandle<()>,
}

// Why the forward last closed a local connection without a channel, which its driver only sees as a closed socket.
#[derive(Clone, Default)]
pub struct ForwardFailure(Arc<Mutex<Option<QueryError>>>);

impl ForwardFailure {
    pub fn take(&self) -> Option<QueryError> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    pub(crate) fn set(&self, error: Option<QueryError>) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = error;
    }
}

// Pipes one accepted local connection through its channel, or notes why there is none and closes it.
async fn serve<L, R>(mut local: L, remote: Result<R, QueryError>, failure: &ForwardFailure)
where
    L: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    R: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    match remote {
        Ok(mut remote) => {
            failure.set(None);
            let _ = tokio::io::copy_bidirectional(&mut local, &mut remote).await;
        }
        Err(error) => failure.set(Some(error)),
    }
}

impl Drop for Forward {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Debug, Clone)]
enum HostKeyProblem {
    Unknown,
    Changed(String),
}

impl SshTunnel {
    pub async fn connect(options: &SshOptions) -> Result<Self, QueryError> {
        let key = match &options.auth {
            SshAuth::Key { path, passphrase } => Some(load_key(path, passphrase.as_deref())?),
            _ => None,
        };
        let known_hosts = if options.ignore_host_key { None } else { Some(known_hosts_path(options)?) };

        let socket = tokio::time::timeout(DIAL_TIMEOUT, TcpStream::connect((options.host.as_str(), options.port)))
            .await
            .map_err(|_| tunnel_error(&format!("cannot reach bastion {}: i/o timeout", options.addr())))?
            .map_err(|err| tunnel_error(&format!("cannot reach bastion {}: {err}", options.addr())))?;
        let problem = Arc::new(Mutex::new(None));
        let known = known_hosts
            .as_ref()
            .map(|path| known_host_keys_path(&options.host, options.port, path).map_err(|err| err.to_string()));
        let recorded = known.as_ref().and_then(|keys| keys.as_ref().ok()).map_or(&[][..], Vec::as_slice);
        let preferred = russh::Preferred {
            kex: key_exchanges().into(),
            key: host_key_order(recorded).into(),
            ..Default::default()
        };
        let mut config = client::Config::default();
        config.keepalive_interval = Some(KEEPALIVE);
        config.inactivity_timeout = None;
        config.preferred = preferred;
        let handler = HostKeyCheck { known, problem: problem.clone() };
        let handshake =
            tokio::time::timeout(DIAL_TIMEOUT, client::connect_stream(Arc::new(config), socket, handler)).await;
        let mut handle = match handshake {
            Ok(Ok(handle)) => handle,
            Ok(Err(err)) => {
                let problem = problem.lock().unwrap_or_else(|e| e.into_inner()).clone();
                return Err(describe_handshake_error(options, known_hosts.as_deref(), problem, &err.to_string()));
            }
            Err(_) => return Err(tunnel_error(&format!("handshake with {} failed: i/o timeout", options.addr()))),
        };

        let authenticated = match &options.auth {
            SshAuth::Password(password) => handle.authenticate_password(&options.username, password).await,
            SshAuth::Key { .. } => {
                let key = key.expect("key loaded above");
                let hash = handle.best_supported_rsa_hash().await.map_err(ssh_error)?.flatten();
                handle.authenticate_publickey(&options.username, PrivateKeyWithHashAlg::new(Arc::new(key), hash)).await
            }
            SshAuth::Agent => return agent_auth(handle, options).await,
        };
        match authenticated.map_err(ssh_error)? {
            AuthResult::Success => Ok(Self { handle: Arc::new(handle) }),
            AuthResult::Failure { .. } => Err(rejected(options)),
        }
    }

    pub fn is_closed(&self) -> bool {
        self.handle.is_closed()
    }

    pub async fn open(&self, host: &str, port: u16) -> Result<ChannelStream<Msg>, QueryError> {
        open_channel(&self.handle, host, port).await
    }
}

// A dead bastion connection is replaced the next time a connection is opened.
pub(crate) struct TunnelSlot {
    options: SshOptions,
    current: tokio::sync::Mutex<Option<Arc<SshTunnel>>>,
}

// Keyed by every tunnel setting, so a connection's databases share one bastion session.
static SHARED_SLOTS: LazyLock<Mutex<HashMap<String, Weak<TunnelSlot>>>> = LazyLock::new(Default::default);

impl TunnelSlot {
    pub(crate) fn new(options: SshOptions) -> Arc<Self> {
        Arc::new(Self { options, current: tokio::sync::Mutex::new(None) })
    }

    pub(crate) fn shared(options: SshOptions) -> Arc<Self> {
        let key = format!("{options:?}");
        let mut slots = SHARED_SLOTS.lock().unwrap_or_else(|e| e.into_inner());
        slots.retain(|_, slot| slot.strong_count() > 0);
        if let Some(slot) = slots.get(&key).and_then(Weak::upgrade) {
            return slot;
        }
        let slot = Self::new(options);
        slots.insert(key, Arc::downgrade(&slot));
        slot
    }

    // Boxed, so the SSH handshake compiles once rather than into every engine that opens a channel.
    pub(crate) fn get(&self) -> BoxFuture<'_, Result<Arc<SshTunnel>, QueryError>> {
        Box::pin(async move {
            let mut current = self.current.lock().await;
            if let Some(tunnel) = current.as_ref().filter(|t| !t.is_closed()) {
                return Ok(tunnel.clone());
            }
            let tunnel = Arc::new(SshTunnel::connect(&self.options).await?);
            *current = Some(tunnel.clone());
            Ok(tunnel)
        })
    }

    pub(crate) async fn open(&self, host: &str, port: u16) -> Result<ChannelStream<Msg>, QueryError> {
        self.get().await?.open(host, port).await
    }

    // Loopback-only listener for drivers like mysql_async. Reopens the bastion connection if it died.
    pub(crate) async fn forward(self: &Arc<Self>, host: &str, port: u16) -> Result<Forward, QueryError> {
        // Opened up front so a target the bastion can't reach fails with the tunnel's reason, not a closed socket.
        let mut first = Some(self.open(host, port).await?);
        let listener = TcpListener::bind("127.0.0.1:0").await.map_err(|err| QueryError::message(err.to_string()))?;
        let addr = listener.local_addr().map_err(|err| QueryError::message(err.to_string()))?;
        let slot = self.clone();
        let host = host.to_string();
        let failure = ForwardFailure::default();
        let noted = failure.clone();
        let task = tokio::spawn(async move {
            while let Ok((local, _)) = listener.accept().await {
                let slot = slot.clone();
                let host = host.clone();
                let first = first.take();
                let noted = noted.clone();
                tokio::spawn(async move {
                    let remote = match first {
                        Some(remote) => Ok(remote),
                        None => slot.open(&host, port).await,
                    };
                    serve(local, remote, &noted).await;
                });
            }
        });
        Ok(Forward { addr, failure, task })
    }
}

async fn open_channel(handle: &Handle<HostKeyCheck>, host: &str, port: u16) -> Result<ChannelStream<Msg>, QueryError> {
    match handle.channel_open_direct_tcpip(host, u32::from(port), "127.0.0.1", 0).await {
        Ok(channel) => Ok(channel.into_stream()),
        Err(err) => Err(tunnel_error(&format!("cannot reach {} from the bastion: {err}", join_host_port(host, port)))),
    }
}

async fn agent_auth(mut handle: Handle<HostKeyCheck>, options: &SshOptions) -> Result<SshTunnel, QueryError> {
    let mut agent = connect_agent().await?;
    let identities =
        agent.request_identities().await.map_err(|err| tunnel_error(&format!("cannot reach ssh-agent: {err}")))?;
    let hash = handle.best_supported_rsa_hash().await.map_err(ssh_error)?.flatten();
    for identity in identities {
        let russh::keys::agent::AgentIdentity::PublicKey { key, .. } = identity else {
            continue;
        };
        if let Ok(AuthResult::Success) =
            handle.authenticate_publickey_with(&options.username, key, hash, &mut agent).await
        {
            return Ok(SshTunnel { handle: Arc::new(handle) });
        }
    }
    Err(rejected(options))
}

#[cfg(unix)]
async fn connect_agent() -> Result<russh::keys::agent::client::AgentClient<tokio::net::UnixStream>, QueryError> {
    let sock = std::env::var_os("SSH_AUTH_SOCK").filter(|s| !s.is_empty());
    let Some(sock) = sock else {
        return Err(tunnel_error("no ssh-agent found (SSH_AUTH_SOCK is not set)"));
    };
    russh::keys::agent::client::AgentClient::connect_uds(sock)
        .await
        .map_err(|err| tunnel_error(&format!("cannot reach ssh-agent: {err}")))
}

#[cfg(windows)]
async fn connect_agent()
-> Result<russh::keys::agent::client::AgentClient<tokio::net::windows::named_pipe::NamedPipeClient>, QueryError> {
    let pipe = std::env::var("SSH_AUTH_SOCK").unwrap_or_else(|_| r"\\.\pipe\openssh-ssh-agent".into());
    russh::keys::agent::client::AgentClient::connect_named_pipe(pipe)
        .await
        .map_err(|err| tunnel_error(&format!("cannot reach ssh-agent: {err}")))
}

fn load_key(path: &Path, passphrase: Option<&str>) -> Result<russh::keys::PrivateKey, QueryError> {
    let pem = std::fs::read_to_string(path)
        .map_err(|err| tunnel_error(&format!("cannot read private key {}: {err}", path.display())))?;
    parse_private_key(&pem, passphrase)
}

pub fn parse_private_key(pem: &str, passphrase: Option<&str>) -> Result<russh::keys::PrivateKey, QueryError> {
    match (decode_secret_key(pem, passphrase), passphrase) {
        (Ok(key), None) if key.is_encrypted() => Err(tunnel_error("private key is encrypted - enter its passphrase")),
        (Ok(key), _) => Ok(key),
        (Err(err), Some(_)) => Err(tunnel_error(&format!("cannot decrypt private key (wrong passphrase?): {err}"))),
        (Err(russh::keys::Error::KeyIsEncrypted), None) => {
            Err(tunnel_error("private key is encrypted - enter its passphrase"))
        }
        (Err(err), None) if err.to_string().to_lowercase().contains("encrypted") => {
            Err(tunnel_error("private key is encrypted - enter its passphrase"))
        }
        (Err(err), None) => Err(tunnel_error(&format!("cannot parse private key: {err}"))),
    }
}

fn known_hosts_path(options: &SshOptions) -> Result<PathBuf, QueryError> {
    if let Some(path) = &options.known_hosts {
        return match std::fs::metadata(path) {
            Ok(_) => Ok(path.clone()),
            Err(err) => Err(tunnel_error(&format!("cannot read known_hosts {}: {err}", path.display()))),
        };
    }
    let home = home_dir()
        .ok_or_else(|| tunnel_error("cannot locate the home directory for known_hosts: $HOME is not defined"))?;
    let path = home.join(".ssh").join("known_hosts");
    if std::fs::metadata(&path).is_err() {
        return Err(tunnel_error(&format!(
            "no known_hosts file at {path} - add the bastion with `{keyscan} >> {path}`, or enable \"Skip host key check\"",
            path = path.display(),
            keyscan = keyscan(options)
        )));
    }
    Ok(path)
}

fn describe_handshake_error(
    options: &SshOptions,
    known_hosts: Option<&Path>,
    problem: Option<HostKeyProblem>,
    err: &str,
) -> QueryError {
    match problem {
        Some(HostKeyProblem::Unknown) => {
            let path = known_hosts
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| Path::new("~").join(".ssh").join("known_hosts").display().to_string());
            tunnel_error(&format!(
                "bastion {host} is not in known_hosts - add it with `{keyscan} >> {path}`, or enable \"Skip host key check\"",
                host = options.host,
                keyscan = keyscan(options)
            ))
        }
        Some(HostKeyProblem::Changed(detail)) => tunnel_error(&format!(
            "host key for {} does not match known_hosts - the bastion key changed, or the connection is being intercepted: {detail}",
            options.host
        )),
        None => tunnel_error(&format!("handshake with {} failed: {err}", options.addr())),
    }
}

fn keyscan(options: &SshOptions) -> String {
    match options.port {
        22 => format!("ssh-keyscan -H {}", options.host),
        port => format!("ssh-keyscan -H -p {port} {}", options.host),
    }
}

fn rejected(options: &SshOptions) -> QueryError {
    tunnel_error(&format!(
        "bastion rejected the credentials for user {:?}: unable to authenticate, no supported methods remain",
        options.username
    ))
}

// A leading ~ resolves to the home directory, so paths can be stored the way users type them.
pub fn expand_path(path: &str) -> Result<PathBuf, QueryError> {
    let path = path.trim();
    if path != "~" && !path.starts_with("~/") && !path.starts_with("~\\") {
        return Ok(PathBuf::from(path));
    }
    let home = home_dir().ok_or_else(|| tunnel_error(&format!("cannot expand {path:?}: $HOME is not defined")))?;
    Ok(if path == "~" { home } else { home.join(&path[2..]) })
}

fn home_dir() -> Option<PathBuf> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var).filter(|h| !h.is_empty()).map(PathBuf::from)
}

fn join_host_port(host: &str, port: u16) -> String {
    if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") }
}

struct HostKeyCheck {
    // The bastion's lines in known_hosts, or None to skip the check.
    known: Option<Result<Vec<(usize, PublicKey)>, String>>,
    problem: Arc<Mutex<Option<HostKeyProblem>>>,
}

impl client::Handler for HostKeyCheck {
    type Error = russh::Error;

    async fn check_server_key(&mut self, server_key: &PublicKeyOrCertificate) -> Result<bool, Self::Error> {
        let Some(known) = &self.known else {
            return Ok(true);
        };
        let verdict = match (server_key, known) {
            (_, Err(err)) => Some(HostKeyProblem::Changed(err.clone())),
            (PublicKeyOrCertificate::PublicKey { key, .. }, Ok(recorded)) => host_key_verdict(key, recorded),
            _ => Some(HostKeyProblem::Unknown),
        };
        let Some(verdict) = verdict else { return Ok(true) };
        *self.problem.lock().unwrap_or_else(|e| e.into_inner()) = Some(verdict);
        Ok(false)
    }
}

// As OpenSSH does: any recorded key may match, and only a recorded key of the same type without a match is a change.
fn host_key_verdict(key: &PublicKey, recorded: &[(usize, PublicKey)]) -> Option<HostKeyProblem> {
    if recorded.iter().any(|(_, known)| known.key_data() == key.key_data()) {
        return None;
    }
    match recorded.iter().find(|(_, known)| known.algorithm() == key.algorithm()) {
        Some(&(line, _)) => Some(HostKeyProblem::Changed(russh::keys::Error::KeyChanged { line }.to_string())),
        None => Some(HostKeyProblem::Unknown),
    }
}

// The key types on record first, as OpenSSH asks, so a bastion that also has a newer type shows the known one.
fn host_key_order(recorded: &[(usize, PublicKey)]) -> Vec<Algorithm> {
    let family = |algorithm: &Algorithm| match algorithm {
        Algorithm::Rsa { .. } => Algorithm::Rsa { hash: None },
        other => other.clone(),
    };
    let on_record =
        |algorithm: &Algorithm| recorded.iter().any(|(_, known)| family(&known.algorithm()) == family(algorithm));
    let (known, rest): (Vec<Algorithm>, Vec<Algorithm>) =
        russh::Preferred::DEFAULT.key.iter().cloned().partition(on_record);
    known.into_iter().chain(rest).collect()
}

// russh offers no Diffie-Hellman group past 14, which some hardened bastions insist on, so they come last.
fn key_exchanges() -> Vec<kex::Name> {
    let large = [kex::DH_G16_SHA512, kex::DH_G18_SHA512, kex::DH_G17_SHA512, kex::DH_G15_SHA512];
    russh::Preferred::DEFAULT.kex.iter().copied().chain(large).collect()
}

fn tunnel_error(message: &str) -> QueryError {
    QueryError::message(format!("ssh tunnel: {message}"))
}

fn ssh_error(err: russh::Error) -> QueryError {
    tunnel_error(&err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engines_with_the_same_tunnel_share_one_bastion_session() {
        let options = |host: &str| SshOptions {
            host: host.into(),
            port: 22,
            username: "u".into(),
            auth: SshAuth::Agent,
            known_hosts: None,
            ignore_host_key: false,
        };
        let a = TunnelSlot::shared(options("bastion-share-test"));
        let b = TunnelSlot::shared(options("bastion-share-test"));
        assert!(Arc::ptr_eq(&a, &b));
        assert!(!Arc::ptr_eq(&a, &TunnelSlot::shared(options("other-bastion-share-test"))));
        let weak = Arc::downgrade(&a);
        drop((a, b));
        assert!(weak.upgrade().is_none(), "the last engine closes the session");
    }

    fn key(base64: &str) -> PublicKey {
        russh::keys::parse_public_key_base64(base64).unwrap()
    }

    const ED25519_OLD: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ";
    const ED25519_NEW: &str = "AAAAC3NzaC1lZDI1NTE5AAAAILIG2T/B0l0gaqj3puu510tu9N1OkQ4znY3LYuEm5zCF";
    const ECDSA: &str = "AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBJ0rbw5bKvLYtp40bSPwjMWir/qIiAtulD98I4ngKVTSij9Z\
                         XoGxjIsOG9MfSPLkFLI87ZnEJE1WyInitYkbGcY=";
    const RSA: &str = "AAAAB3NzaC1yc2EAAAADAQABAAAAgQCzwXHhiBQQfJttL34R4BxwOr1u39gOs+eQMDsKIOzDsbRs+S50MBTGfRQ6uWOZtXtF/uEgp\
                       JFM0IHirKs1o4Di5VjMPGOulXcaah6GzMutvAb//1IupxweDrCM4jazt63IhyXpSaIio/zZLBPF4kITQiG15R78WFTEd69ylL0OHQ==";

    #[test]
    fn a_host_key_may_match_any_recorded_key() {
        let (old, new, ecdsa) = (key(ED25519_OLD), key(ED25519_NEW), key(ECDSA));
        assert!(host_key_verdict(&new, &[(1, old.clone()), (2, new.clone())]).is_none(), "rotated, both on record");
        let changed = host_key_verdict(&new, &[(1, ecdsa.clone()), (4, old)]);
        assert!(matches!(changed, Some(HostKeyProblem::Changed(detail)) if detail.contains("line 4")));
        assert!(matches!(host_key_verdict(&new, &[(1, ecdsa)]), Some(HostKeyProblem::Unknown)));
        assert!(matches!(host_key_verdict(&new, &[]), Some(HostKeyProblem::Unknown)));
    }

    #[test]
    fn key_types_on_record_are_asked_for_first() {
        let default = russh::Preferred::DEFAULT.key.to_vec();
        assert_eq!(host_key_order(&[]), default);
        let order = host_key_order(&[(1, key(ECDSA))]);
        assert_eq!(order[0], Algorithm::Ecdsa { curve: russh::keys::EcdsaCurve::NistP256 });
        assert_eq!(order.len(), default.len());
        let order = host_key_order(&[(1, key(RSA))]);
        assert!(order[..3].iter().all(|a| matches!(a, Algorithm::Rsa { .. })), "{order:?}");
    }

    #[test]
    fn keyscan_names_a_port_other_than_22() {
        let mut options = SshOptions {
            host: "bastion".into(),
            port: 22,
            username: "u".into(),
            auth: SshAuth::Agent,
            known_hosts: None,
            ignore_host_key: false,
        };
        assert_eq!(keyscan(&options), "ssh-keyscan -H bastion");
        options.port = 2222;
        assert_eq!(keyscan(&options), "ssh-keyscan -H -p 2222 bastion");
    }

    #[tokio::test]
    async fn a_connection_without_a_channel_leaves_the_reason_behind() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};
        let failure = ForwardFailure::default();
        let (local, mut driver) = duplex(64);
        let refused: Result<tokio::io::DuplexStream, _> = Err(tunnel_error("cannot reach db:3306 from the bastion"));
        serve(local, refused, &failure).await;
        assert_eq!(driver.read(&mut [0; 8]).await.unwrap(), 0, "the driver sees a closed socket");
        let noted = failure.clone().take().expect("the tunnel's reason is kept");
        assert!(noted.message.contains("from the bastion"), "{noted:?}");
        assert!(failure.take().is_none(), "said once");

        failure.set(Some(tunnel_error("old")));
        let (local, mut driver) = duplex(64);
        let (remote, mut target) = duplex(64);
        let served = tokio::spawn({
            let failure = failure.clone();
            async move { serve(local, Ok(remote), &failure).await }
        });
        driver.write_all(b"hi").await.unwrap();
        let mut got = [0; 2];
        target.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"hi");
        assert!(failure.take().is_none(), "a channel that opens clears an older reason");
        drop((driver, target));
        served.await.unwrap();
    }

    #[test]
    fn expands_home_paths() {
        let home = home_dir().expect("home");
        assert_eq!(expand_path("~").unwrap(), home);
        assert_eq!(expand_path(" ~/.ssh/id_ed25519 ").unwrap(), home.join(".ssh/id_ed25519"));
        assert_eq!(expand_path("/etc/ssh/key").unwrap(), PathBuf::from("/etc/ssh/key"));
        assert_eq!(expand_path("~other/key").unwrap(), PathBuf::from("~other/key"));
        assert_eq!(expand_path("relative/id_rsa").unwrap(), PathBuf::from("relative/id_rsa"));
        assert_eq!(expand_path("/tmp/we~ird").unwrap(), PathBuf::from("/tmp/we~ird"));
    }

    #[test]
    fn incomplete_configs_are_refused() {
        let cfg = |host: &str, user: &str, auth: &str| SshConfig {
            enabled: true,
            host: host.into(),
            username: user.into(),
            auth: auth.into(),
            ignore_host_key: true,
            ..Default::default()
        };
        let cases = [
            (cfg("", "dev", SSH_AUTH_AGENT), "bastion host is required"),
            (cfg("h", "", SSH_AUTH_AGENT), "bastion username is required"),
            (cfg("h", "d", SSH_AUTH_KEY), "private key file is required"),
            (cfg("h", "d", "carrier-pigeon"), "unknown authentication method"),
        ];
        for (ssh, want) in cases {
            let err = SshOptions::from_config(&ssh).expect_err(want);
            assert!(err.message.contains(want), "{err:?}");
        }
    }
}
