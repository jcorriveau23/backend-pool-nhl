use config::{Config, ConfigError, Environment, File};
use serde::Deserialize;
use std::fmt;

#[derive(Debug, Clone, Deserialize)]
pub struct Server {
    // Interface to bind to. Defaults to 0.0.0.0 so the server is reachable when
    // running inside a container (127.0.0.1 would only bind the container's own
    // loopback, which published-port forwarding can't reach).
    #[serde(default = "default_host")]
    pub host: String,
    pub port: u16,

    // Prometheus scrape port, on its own listener so `/metrics` can never be
    // reached through the routes Caddy proxies. Defaulted rather than required
    // so no config file has to change to pick this up — override with
    // APP_SERVER__METRICS_PORT if 9000 is ever taken.
    #[serde(default = "default_metrics_port")]
    pub metrics_port: u16,
}

fn default_host() -> String {
    "0.0.0.0".to_string()
}

fn default_metrics_port() -> u16 {
    9000
}

#[derive(Debug, Clone, Deserialize)]
pub struct Logger {
    pub level: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Database {
    pub uri: String,
    pub name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Redis {
    pub uri: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Auth {
    // The endpoint hosted by hanko where is stored the JWKS to validate the jwt token.
    pub jwks_url: String,

    // The token audience to be able to validate the token (i.g., slapshot.xyz).
    pub token_audience: String,
}

/// What the scheduled jobs authenticate with.
///
/// The automatic settlement is run by a systemd timer on the host rather than
/// by a person, so it has no Hanko account and no JWT. It presents this shared
/// secret instead, as a bearer token, and the server compares it in constant
/// time.
///
/// Defaulted to `None` rather than required, so no config file has to carry a
/// secret and a deployment that has not set one simply has no job endpoint:
/// the route refuses every caller when this is unset, which is the side to
/// fail on for something that eliminates people. Supply it at deploy time with
/// `APP_JOBS__TOKEN`, the same way the database URI is supplied.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Jobs {
    #[serde(default)]
    pub token: Option<String>,
}

/// What the server signs push notifications with.
///
/// Only the private key is configured. The public key the browser needs is
/// derived from it at startup rather than set beside it — two halves of one
/// keypair in two environment variables is a mismatch waiting to happen, and
/// the symptom is every subscription silently refusing to deliver.
///
/// `subject` is the VAPID `sub` claim: a `mailto:` address or the site's URL,
/// which the push services use to reach whoever runs the sender if something
/// goes wrong. Apple's gateway insists on one.
///
/// Both default to `None`, so a deployment that has set no key simply has no
/// push: the endpoints refuse, the browser is told there is no key, and nothing
/// asks anybody for permission. Supply it at deploy time with
/// `APP_PUSH__PRIVATE_KEY`, the way the database URI is supplied.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Push {
    /// The raw P-256 private key, base64url without padding — the form
    /// `web-push generate-vapid-keys` and every other VAPID generator emits,
    /// not an openssl PEM.
    #[serde(default)]
    pub private_key: Option<String>,

    #[serde(default)]
    pub subject: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Settings {
    pub environment: String,
    pub server: Server,
    pub logger: Logger,
    pub database: Database,
    pub redis: Redis,
    pub auth: Auth,
    // Defaulted so an existing config file keeps parsing: a deployment with no
    // job token has no job endpoint, which is a working configuration.
    #[serde(default)]
    pub jobs: Jobs,
    // Defaulted so an existing config file keeps parsing: a deployment with no
    // push key has no notifications, which is a working configuration.
    #[serde(default)]
    pub push: Push,
}

impl Settings {
    pub fn new() -> Result<Self, ConfigError> {
        let config = if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        };

        let builder = Config::builder()
            // Optional, because production supplies every value through APP_*
            .add_source(File::with_name(&format!("config/{config}")).required(false))
            // Env vars override file values, e.g. APP_DATABASE__URI, APP_AUTH__JWKS_URL.
            // Lets secrets be injected at deploy time instead of living in the config file.
            .add_source(
                Environment::with_prefix("APP")
                    .prefix_separator("_")
                    .separator("__"),
            );

        builder
            .build()?
            // Deserialize (and thus freeze) the entire configuration.
            .try_deserialize()
    }
}

impl fmt::Display for Server {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "http://localhost:{}", self.port)
    }
}
