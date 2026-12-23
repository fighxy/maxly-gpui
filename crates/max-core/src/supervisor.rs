use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use bytes::Bytes;
use max_identity::Environment;
use max_proto::Opcode;
use max_proto::redact::redact_urls;
use max_proto::schema::packets::sessions_close;
use max_store::{Profile, TokenStore};
use max_transport::{Incoming, Response, Transport, connect, tls_config_for};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::account::NoParams;
use crate::{CoreConfig, CoreError, LoginResponse, Result, Session, SyncState};

/// A byte stream the core can run a session over.
pub trait Stream: AsyncRead + AsyncWrite + Send + Unpin + 'static {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin + 'static> Stream for T {}

/// The future [`Connector::connect`] returns.
pub type ConnectFuture<'a> = Pin<Box<dyn Future<Output = Result<Box<dyn Stream>>> + Send + 'a>>;

/// Opens connections for the [`Supervisor`].
pub trait Connector: Send + Sync + 'static {
    /// Open a new connection.
    fn connect(&self) -> ConnectFuture<'_>;
}

/// TLS to the configured endpoint.
pub struct TlsConnector {
    config: CoreConfig,
}

impl TlsConnector {
    /// A connector for `config.endpoint`.
    pub fn new(config: CoreConfig) -> TlsConnector {
        TlsConnector { config }
    }
}

impl Connector for TlsConnector {
    fn connect(&self) -> ConnectFuture<'_> {
        Box::pin(async move {
            let stream = connect(
                &self.config.endpoint,
                tls_config_for(&self.config.endpoint.host)?,
                self.config.connect_timeout,
            )
            .await?;
            Ok(Box::new(stream) as Box<dyn Stream>)
        })
    }
}

/// What the supervisor reports.
#[derive(Debug)]
pub enum CoreEvent {
    /// `SESSION_INIT` succeeded on a new connection.
    Connected,
    /// `LOGIN` succeeded; the initial sync.
    LoggedIn(Box<LoginResponse>),
    /// The profile has no token: log in through a [`Session`] first.
    AuthRequired,
    /// A server push.
    Push(Response),
    /// The connection ended; the supervisor reconnects after a delay.
    Disconnected(String),
}

/// Requests through whatever connection is current.
#[derive(Clone)]
pub struct SupervisorHandle {
    current: Arc<Mutex<Option<Transport>>>,
    stop: CancellationToken,
    token: TokenStore,
    interactive: Arc<AtomicBool>,
}

impl SupervisorHandle {
    /// The current logged-in connection; [`max_transport::TransportError::Closed`] while
    /// reconnecting.
    pub fn transport(&self) -> Result<Transport> {
        self.current
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or(CoreError::Transport(max_transport::TransportError::Closed))
    }

    /// Send a request on the current connection.
    pub async fn request(&self, opcode: u16, payload: impl Into<Bytes>) -> Result<Response> {
        Ok(self.transport()?.request(opcode, payload).await?)
    }

    /// End this session on the server (`LOGOUT`), forget the token and stop. The token is
    /// forgotten even when the server cannot be reached, so the next start asks to log in.
    pub async fn logout(&self) -> Result<()> {
        let sent = match self.transport() {
            Ok(t) => t
                .call::<_, rmpv::Value>(Opcode::Logout, &NoParams {})
                .await
                .map(drop)
                .map_err(CoreError::from),
            Err(e) => Err(e),
        };
        let cleared = self.token.clear();
        self.stop();
        cleared?;
        if let Err(e) = sent {
            debug!(error = %e, "logout request failed; token forgotten anyway");
        }
        Ok(())
    }

    /// End every other session of the account (`SESSIONS_CLOSE`) and keep the new token the
    /// server issues for this one.
    pub async fn close_other_sessions(&self) -> Result<()> {
        let r: sessions_close::Response = self
            .transport()?
            .call(Opcode::SessionsClose, &NoParams {})
            .await?;
        if !r.token.is_empty() {
            self.token.set(&r.token)?;
        }
        Ok(())
    }

    /// Set whether this session presents itself as interactive/online: flips the shared
    /// flag used by the current transport's `PING` task immediately and by `LOGIN.interactive`
    /// on future reconnects. Keepalive pings continue either way.
    pub fn set_interactive(&self, interactive: bool) {
        self.interactive.store(interactive, Ordering::Relaxed);
    }

    /// Whether the session currently reports itself as interactive/online.
    pub fn is_interactive(&self) -> bool {
        self.interactive.load(Ordering::Relaxed)
    }

    /// Stop the supervisor and close the connection.
    pub fn stop(&self) {
        self.stop.cancel();
        if let Some(t) = self
            .current
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            t.close();
        }
    }
}

/// Keeps a logged-in session running: connect, `SESSION_INIT`, `LOGIN` with the saved token,
/// forward pushes, and on any loss start again after the backoff delay.
pub struct Supervisor;

impl Supervisor {
    /// Start supervising `profile`. The task owns the profile until it stops.
    pub fn spawn(
        config: CoreConfig,
        connector: Arc<dyn Connector>,
        profile: Profile,
        env: Environment,
    ) -> (SupervisorHandle, mpsc::UnboundedReceiver<CoreEvent>) {
        let (events, rx) = mpsc::unbounded_channel();
        let handle = SupervisorHandle {
            current: Arc::new(Mutex::new(None)),
            stop: CancellationToken::new(),
            token: profile.token_store(),
            interactive: Arc::new(AtomicBool::new(config.transport.interactive)),
        };
        tokio::spawn(run(config, connector, profile, env, handle.clone(), events));
        (handle, rx)
    }
}

async fn run(
    config: CoreConfig,
    connector: Arc<dyn Connector>,
    mut profile: Profile,
    env: Environment,
    handle: SupervisorHandle,
    events: mpsc::UnboundedSender<CoreEvent>,
) {
    let mut backoff = config.backoff.clone();
    let sync = SyncState::default();
    while !handle.stop.is_cancelled() {
        let reason = match one_connection(
            &config,
            connector.as_ref(),
            &mut profile,
            &env,
            &sync,
            &handle,
            &events,
        )
        .await
        {
            Ok(Outcome::NoToken) => {
                let _ = events.send(CoreEvent::AuthRequired);
                return;
            }
            Ok(Outcome::Ended(reason)) => {
                backoff.reset();
                reason
            }
            Err(e) => e.to_string(),
        };
        *handle
            .current
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
        if handle.stop.is_cancelled() {
            return;
        }
        warn!(reason = %redact_urls(&reason), "disconnected");
        let _ = events.send(CoreEvent::Disconnected(reason));
        let delay = backoff.next_delay();
        debug!(?delay, "reconnecting");
        tokio::select! {
            () = handle.stop.cancelled() => return,
            () = tokio::time::sleep(delay) => {}
        }
    }
}

enum Outcome {
    NoToken,
    Ended(String),
}

async fn one_connection(
    config: &CoreConfig,
    connector: &dyn Connector,
    profile: &mut Profile,
    env: &Environment,
    sync: &SyncState,
    handle: &SupervisorHandle,
    events: &mpsc::UnboundedSender<CoreEvent>,
) -> Result<Outcome> {
    let Some(token) = profile.auth_token()? else {
        return Ok(Outcome::NoToken);
    };
    let started = Instant::now();
    let stream = connector.connect().await?;
    debug!(
        elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
        "transport connected"
    );
    let session =
        Session::start_with_interactive(stream, config, profile, env, handle.interactive.clone())
            .await?;
    debug!(
        elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
        "session ready"
    );
    let _ = events.send(CoreEvent::Connected);
    let login_flag = handle.interactive.load(Ordering::Relaxed);
    let login = session.login(&token, sync, login_flag).await?;
    info!(
        elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
        "logged in"
    );
    let _ = events.send(CoreEvent::LoggedIn(Box::new(login)));
    let (transport, mut pushes) = session.into_parts();
    *handle
        .current
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(transport);
    loop {
        tokio::select! {
            () = handle.stop.cancelled() => return Ok(Outcome::Ended("stopped".into())),
            item = pushes.recv() => match item {
                Some(Incoming::Push(p)) => { let _ = events.send(CoreEvent::Push(p)); }
                Some(Incoming::Closed(err)) => {
                    return Ok(Outcome::Ended(err.map_or_else(|| "closed".to_string(), |e| e.to_string())));
                }
                None => return Ok(Outcome::Ended("closed".into())),
            },
        }
    }
}
