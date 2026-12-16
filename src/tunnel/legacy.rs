//! Configuration of the deprecated [`Tunnel`](super::Tunnel): its field-by-field builder
//! and the environment variables it has always read, including the unprefixed aliases
//! (`RESTATE_ENVIRONMENT_ID`, `RESTATE_TUNNEL_NAME`, `RESTATE_SIGNING_PUBLIC_KEY`,
//! `RESTATE_TUNNEL_SERVERS_SRV`, `RESTATE_TUNNEL_WORKER_ID`), which [`connect`](super::connect)
//! does not read.
//!
//! Resolution, precedence and validation are unchanged. The result is handed to the
//! restate-sdk-shared-core engine as a connect key built from the resolved coordinates,
//! with the token, the tunnel servers and the worker id passed explicitly, so the engine
//! reads nothing from the environment itself.

use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;

use restate_sdk_shared_core::IdentityVerifier;
use restate_sdk_shared_core::cloud_keys::{ConnectKey, KeyError as CloudKeyError};
use restate_sdk_shared_core::tunnel::{
    ConfigError as EngineConfigError, ConnectOptions as EngineConnectOptions, Servers, Token,
    TunnelEngineOptions,
};

pub(crate) const TUNNEL_NAME_ENV: &str = "RESTATE_INPROC_TUNNEL_NAME";
pub(crate) const ENVIRONMENT_ID_ENV: &str = "RESTATE_INPROC_ENVIRONMENT_ID";
pub(crate) const CLOUD_REGION_ENV: &str = "RESTATE_INPROC_CLOUD_REGION";
pub(crate) const SIGNING_PUBLIC_KEY_ENV: &str = "RESTATE_INPROC_SIGNING_PUBLIC_KEY";
pub(crate) const AUTH_TOKEN_FILE_ENV: &str = "RESTATE_INPROC_AUTH_TOKEN_FILE";
pub(crate) const AUTH_TOKEN_ENV: &str = "RESTATE_AUTH_TOKEN";
pub(crate) const TUNNEL_WORKER_ID_ENV: &str = "RESTATE_TUNNEL_WORKER_ID";

// Unprefixed aliases matching the names Restate Cloud injects into a deployed
// container (and the standalone tunnel client's own variables). Each is a
// fallback consulted only when the `RESTATE_INPROC_*` primary above is unset,
// so existing operator-managed deployments keep their current behaviour.
pub(crate) const TUNNEL_NAME_ENV_ALIAS: &str = "RESTATE_TUNNEL_NAME";
pub(crate) const ENVIRONMENT_ID_ENV_ALIAS: &str = "RESTATE_ENVIRONMENT_ID";
pub(crate) const SIGNING_PUBLIC_KEY_ENV_ALIAS: &str = "RESTATE_SIGNING_PUBLIC_KEY";
pub(crate) const TUNNEL_SERVERS_SRV_ENV: &str = "RESTATE_TUNNEL_SERVERS_SRV";

/// The prefix of a Restate Cloud key (see restate-sdk-shared-core's `cloud_keys`).
const CLOUD_KEY_PREFIX: &str = "rstcloudv1_";

/// The region a synthesized connect key names when the configuration has none (explicit
/// tunnel servers or an SRV name). It is never used to find servers: the legacy
/// configuration always passes its servers explicitly.
const UNKNOWN_REGION_DOMAIN: &str = "custom.restate.cloud";

/// Unresolved tunnel configuration populated by the public builder.
///
/// Every field is crate-visible so `Tunnel` can offer its public, consuming
/// builder methods without duplicating configuration state here.
#[derive(Clone, Default)]
pub(crate) struct Config {
    pub(crate) region: Option<String>,
    pub(crate) tunnel_servers_srv: Option<String>,
    pub(crate) tunnel_servers: Option<Vec<String>>,
    pub(crate) environment_id: Option<String>,
    pub(crate) auth_token: Option<String>,
    pub(crate) auth_token_file: Option<PathBuf>,
    pub(crate) signing_public_key: Option<String>,
    pub(crate) tunnel_name: Option<String>,
    pub(crate) tunnel_worker_id: Option<String>,
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("region", &self.region)
            .field("tunnel_servers_srv", &self.tunnel_servers_srv)
            .field("tunnel_servers", &self.tunnel_servers)
            .field("environment_id", &self.environment_id)
            .field("auth_token", &self.auth_token.as_ref().map(|_| Redacted))
            .field("auth_token_file", &self.auth_token_file)
            .field("signing_public_key", &self.signing_public_key)
            .field("tunnel_name", &self.tunnel_name)
            .field("tunnel_worker_id", &self.tunnel_worker_id)
            .finish()
    }
}

impl Config {
    /// Apply the environment fallbacks and perform all startup validation, including
    /// the initial token-file read and the signing-key parse.
    pub(crate) fn resolve(&self) -> Result<TunnelEngineOptions, ConfigError> {
        self.resolve_with_env(|name| std::env::var_os(name))
    }

    fn resolve_with_env(
        &self,
        env: impl Fn(&str) -> Option<OsString>,
    ) -> Result<TunnelEngineOptions, ConfigError> {
        let options = self.connect_options_with_env(env)?;
        // Everything is explicit by now: the engine must not consult the environment
        // (for example RESTATE_CONNECT_KEY, which this configuration never read).
        TunnelEngineOptions::resolve_with_env(options, |_| Ok(None)).map_err(ConfigError::Engine)
    }

    /// The engine's connect options for this configuration, before the engine's own
    /// validation (server addresses, the token-file preflight).
    fn connect_options_with_env(
        &self,
        env: impl Fn(&str) -> Option<OsString>,
    ) -> Result<EngineConnectOptions, ConfigError> {
        let (servers, region) = self.resolve_discovery(&env)?;
        let environment_id = option_or_env_string(
            self.environment_id.as_deref(),
            ENVIRONMENT_ID_ENV,
            ENVIRONMENT_ID_ENV_ALIAS,
            "environment_id",
            &env,
        )?;
        if !valid_environment_id(&environment_id) {
            return Err(ConfigError::InvalidEnvironmentId);
        }

        let tunnel_name = option_or_env_string(
            self.tunnel_name.as_deref(),
            TUNNEL_NAME_ENV,
            TUNNEL_NAME_ENV_ALIAS,
            "tunnel_name",
            &env,
        )?;
        if !valid_tunnel_name(&tunnel_name) {
            return Err(ConfigError::InvalidTunnelName);
        }

        let signing_public_key = option_or_env_string(
            self.signing_public_key.as_deref(),
            SIGNING_PUBLIC_KEY_ENV,
            SIGNING_PUBLIC_KEY_ENV_ALIAS,
            "signing_public_key",
            &env,
        )?;
        IdentityVerifier::new(&[signing_public_key.as_str()])
            .map_err(ConfigError::SigningPublicKey)?;

        // `None` lets the engine generate its default (`<hostname>-<8 hex>`).
        let worker_id = match nonempty(self.tunnel_worker_id.as_deref()) {
            Some(worker_id) => Some(worker_id.to_owned()),
            None => env_string(TUNNEL_WORKER_ID_ENV, &env)?,
        };
        if let Some(worker_id) = &worker_id {
            require_header_safe(worker_id, "tunnel_worker_id")?;
        }

        let token = self.resolve_auth_token(&env)?;

        let region_domain = match region {
            Some(region) => format!("{region}.restate.cloud"),
            None => UNKNOWN_REGION_DOMAIN.to_owned(),
        };
        let key = connect_key(&environment_id, &region_domain, &signing_public_key)?;

        Ok(EngineConnectOptions {
            name: Some(tunnel_name),
            key: Some(key),
            token: Some(token),
            servers: Some(servers),
            worker_id,
            ..EngineConnectOptions::default()
        })
    }

    /// The tunnel servers, and the region when one selected them.
    fn resolve_discovery(
        &self,
        env: &impl Fn(&str) -> Option<OsString>,
    ) -> Result<(Servers, Option<String>), ConfigError> {
        let explicit_region = nonempty(self.region.as_deref());
        let explicit_srv = nonempty(self.tunnel_servers_srv.as_deref());
        let explicit_servers = self.tunnel_servers.as_ref();

        let explicit_count = usize::from(explicit_region.is_some())
            + usize::from(explicit_srv.is_some())
            + usize::from(explicit_servers.is_some());
        if explicit_count > 1 {
            return Err(ConfigError::MultipleDiscoverySources);
        }

        if let Some(addresses) = explicit_servers {
            if addresses.is_empty() {
                // An explicitly supplied server list suppresses an injected
                // region, even if empty, so configuration mistakes stay loud.
                return Err(ConfigError::EmptyTunnelServers);
            }
            // The engine parses and validates each address.
            return Ok((Servers::Explicit(addresses.clone()), None));
        }

        if let Some(srv) = explicit_srv {
            validate_srv_name(srv)?;
            return Ok((Servers::Srv(srv.to_owned()), None));
        }

        // With no explicit builder discovery source, honour the unprefixed SRV
        // name Restate Cloud injects (and the standalone client uses) before
        // deriving one from a region.
        if explicit_region.is_none()
            && let Some(srv) = env_string(TUNNEL_SERVERS_SRV_ENV, env)?
        {
            validate_srv_name(&srv)?;
            return Ok((Servers::Srv(srv), None));
        }

        let region = match explicit_region {
            Some(region) => Some(region.to_owned()),
            None => env_string(CLOUD_REGION_ENV, env)?,
        }
        .ok_or(ConfigError::MissingDiscoverySource)?;
        validate_region(&region)?;
        Ok((Servers::Srv(srv_name_for_region(&region)), Some(region)))
    }

    /// Resolve the token source with the following precedence, highest first:
    /// 1. the explicit builder `auth_token` (direct token),
    /// 2. the explicit builder `auth_token_file`,
    /// 3. the `RESTATE_AUTH_TOKEN` environment variable (direct token),
    /// 4. the `RESTATE_INPROC_AUTH_TOKEN_FILE` environment variable.
    ///
    /// Explicit builder options always win over the environment, and within a
    /// tier a direct token wins over a token file. Only the file source is
    /// reread per dial, so an environment-supplied direct token is fixed for the
    /// process lifetime.
    fn resolve_auth_token(
        &self,
        env: &impl Fn(&str) -> Option<OsString>,
    ) -> Result<Token, ConfigError> {
        if let Some(token) = nonempty(self.auth_token.as_deref()) {
            require_header_safe(token, "auth_token")?;
            return Ok(Token::Literal(token.to_owned()));
        }

        if let Some(path) = self
            .auth_token_file
            .as_deref()
            .filter(|path| !path.as_os_str().is_empty())
        {
            return Ok(Token::File(path.to_owned()));
        }

        if let Some(token) = env_string(AUTH_TOKEN_ENV, env)? {
            require_header_safe(&token, "auth_token")?;
            return Ok(Token::Literal(token));
        }

        let path = env(AUTH_TOKEN_FILE_ENV)
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .ok_or(ConfigError::MissingAuthToken)?;
        Ok(Token::File(path))
    }
}

/// The connect key for already-validated coordinates: `rstcloudv1_` followed by the
/// base58 encoding of a query string (the format restate-sdk-shared-core's `cloud_keys`
/// documents). It carries no API key: the token travels separately.
fn connect_key(
    environment_id: &str,
    region_domain: &str,
    signing_public_key: &str,
) -> Result<String, ConfigError> {
    // Every value is made of unreserved characters (validated above), so nothing needs
    // percent-encoding.
    let query =
        format!("envid={environment_id}&region={region_domain}&signingkey={signing_public_key}");
    let key = format!("{CLOUD_KEY_PREFIX}{}", bs58::encode(query).into_string());
    // Check it here, so a failure names the configuration rather than "the key option".
    ConnectKey::parse(&key).map_err(ConfigError::InvalidCoordinates)?;
    Ok(key)
}

#[derive(Clone, Copy)]
struct Redacted;

impl fmt::Debug for Redacted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

fn require_header_safe(value: &str, field: &'static str) -> Result<(), ConfigError> {
    if header_safe(value) {
        Ok(())
    } else {
        Err(ConfigError::InvalidHeaderValue(field))
    }
}

fn header_safe(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
}

fn nonempty(value: Option<&str>) -> Option<&str> {
    value.filter(|value| !value.is_empty())
}

fn option_or_env_string(
    option: Option<&str>,
    env_name: &'static str,
    alias: &'static str,
    field: &'static str,
    env: &impl Fn(&str) -> Option<OsString>,
) -> Result<String, ConfigError> {
    if let Some(value) = nonempty(option) {
        return Ok(value.to_owned());
    }
    env_string_with_alias(env_name, alias, env)?.ok_or(ConfigError::MissingRequired {
        field,
        env: env_name,
    })
}

/// Read `name`, falling back to the unprefixed `alias` when the primary is
/// unset or empty. The `RESTATE_INPROC_*` primary always wins so operator
/// injection keeps precedence over a stray unprefixed variable.
fn env_string_with_alias(
    name: &'static str,
    alias: &'static str,
    env: &impl Fn(&str) -> Option<OsString>,
) -> Result<Option<String>, ConfigError> {
    if let Some(value) = env_string(name, env)? {
        return Ok(Some(value));
    }
    env_string(alias, env)
}

fn env_string(
    name: &'static str,
    env: &impl Fn(&str) -> Option<OsString>,
) -> Result<Option<String>, ConfigError> {
    let Some(value) = env(name) else {
        return Ok(None);
    };
    if value.is_empty() {
        return Ok(None);
    }
    value
        .into_string()
        .map(Some)
        .map_err(|_| ConfigError::NonUnicodeEnvironment(name))
}

fn valid_environment_id(value: &str) -> bool {
    value
        .strip_prefix("env_")
        .is_some_and(|tail| !tail.is_empty() && tail.bytes().all(is_identifier_byte))
}

fn valid_tunnel_name(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn is_identifier_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')
}

fn validate_region(region: &str) -> Result<(), ConfigError> {
    let valid = !region.is_empty()
        && region.split('.').all(|label| {
            !label.is_empty()
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        });
    if valid {
        Ok(())
    } else {
        Err(ConfigError::InvalidRegion(region.to_owned()))
    }
}

fn validate_srv_name(name: &str) -> Result<(), ConfigError> {
    let valid = !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
    if valid {
        Ok(())
    } else {
        Err(ConfigError::InvalidSrvName(name.to_owned()))
    }
}

pub(crate) fn srv_name_for_region(region: &str) -> String {
    format!("tunnel.{region}.restate.cloud")
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ConfigError {
    #[error("tunnel: {field} is required (pass the option or set {env})")]
    MissingRequired {
        field: &'static str,
        env: &'static str,
    },
    #[error(
        "tunnel: specify one of region, tunnel_servers_srv, or tunnel_servers (or set {CLOUD_REGION_ENV} or {TUNNEL_SERVERS_SRV_ENV})"
    )]
    MissingDiscoverySource,
    #[error("tunnel: specify exactly one of region, tunnel_servers_srv, or tunnel_servers")]
    MultipleDiscoverySources,
    #[error("tunnel: tunnel_servers must not be empty")]
    EmptyTunnelServers,
    #[error(
        "tunnel: auth_token is required (pass it explicitly, or set {AUTH_TOKEN_ENV} or {AUTH_TOKEN_FILE_ENV})"
    )]
    MissingAuthToken,
    #[error("tunnel: invalid region {0:?}")]
    InvalidRegion(String),
    #[error("tunnel: invalid tunnel_servers_srv {0:?}")]
    InvalidSrvName(String),
    #[error("tunnel: environment_id must be env_ followed by alphanumerics, '_' or '-'")]
    InvalidEnvironmentId,
    #[error("tunnel: tunnel_name may contain only letters, digits, '.', '_' or '-'")]
    InvalidTunnelName,
    #[error(
        "tunnel: {0} contains characters that cannot travel in an HTTP header (whitespace or non-printable)"
    )]
    InvalidHeaderValue(&'static str),
    #[error("tunnel: environment variable {0} is not valid UTF-8")]
    NonUnicodeEnvironment(&'static str),
    #[error("tunnel: invalid signing_public_key: {0}")]
    SigningPublicKey(#[source] restate_sdk_shared_core::KeyError),
    #[error("tunnel: invalid environment_id, region or signing_public_key: the value {0}")]
    InvalidCoordinates(#[source] CloudKeyError),
    #[error("tunnel: {0}")]
    Engine(#[source] EngineConfigError),
}

#[cfg(test)]
mod tests {
    use super::*;
    use restate_sdk_shared_core::tunnel::{ConfigSource, TokenError};
    use std::collections::HashMap;
    use std::ffi::OsStr;
    use std::fs;

    const SIGNING_KEY: &str = "publickeyv1_ChjENKeMvCtRnqG2mrBK1HmPKufgFUc98K8B3ononQvp";

    fn valid_config() -> Config {
        Config {
            region: Some("us".into()),
            environment_id: Some("env_abc123".into()),
            auth_token: Some("key_xyz.secret".into()),
            signing_public_key: Some(SIGNING_KEY.into()),
            tunnel_name: Some("greeter-abc123".into()),
            tunnel_worker_id: Some("worker-test".into()),
            ..Config::default()
        }
    }

    fn env_map(values: &[(&str, &OsStr)]) -> HashMap<String, OsString> {
        values
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    /// The engine's connect options, before the engine's own validation.
    fn options_with(
        config: &Config,
        values: &[(&str, &OsStr)],
    ) -> Result<EngineConnectOptions, ConfigError> {
        let env = env_map(values);
        config.connect_options_with_env(|name| env.get(name).cloned())
    }

    /// The fully resolved engine options.
    fn resolve_with(
        config: &Config,
        values: &[(&str, &OsStr)],
    ) -> Result<TunnelEngineOptions, ConfigError> {
        let env = env_map(values);
        config.resolve_with_env(|name| env.get(name).cloned())
    }

    fn key_of(options: &EngineConnectOptions) -> ConnectKey {
        ConnectKey::parse(options.key.as_deref().expect("a connect key")).unwrap()
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let unique = format!(
                "restate-rust-tunnel-legacy-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            );
            let path = std::env::temp_dir().join(unique);
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, bytes).unwrap();
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn coordinates_travel_as_a_connect_key_without_an_api_key() {
        let options = options_with(&valid_config(), &[]).unwrap();
        let key = key_of(&options);
        assert_eq!(key.environment_id, "env_abc123");
        assert_eq!(key.region, "us.restate.cloud");
        assert_eq!(key.signing_public_key, SIGNING_KEY);
        assert_eq!(key.api_key, None);
        assert_eq!(options.token, Some(Token::Literal("key_xyz.secret".into())));
        assert_eq!(
            options.servers,
            Some(Servers::Srv(srv_name_for_region("us")))
        );

        let engine = resolve_with(&valid_config(), &[]).unwrap();
        assert_eq!(engine.name, "greeter-abc123");
        assert_eq!(engine.environment_id, "env_abc123");
        assert_eq!(engine.region, "us.restate.cloud");
        assert_eq!(engine.source, ConfigSource::Code);
    }

    #[test]
    fn explicit_servers_resolve_without_a_region() {
        let mut config = valid_config();
        config.region = None;
        config.tunnel_servers = Some(vec!["http://127.0.0.1:19080".into()]);
        let options = options_with(&config, &[]).unwrap();
        assert_eq!(key_of(&options).region, UNKNOWN_REGION_DOMAIN);
        assert_eq!(
            options.servers,
            Some(Servers::Explicit(vec!["http://127.0.0.1:19080".into()]))
        );
        resolve_with(&config, &[]).unwrap();
    }

    #[test]
    fn the_engine_does_not_read_the_connect_key_variable() {
        // The deprecated configuration never read RESTATE_CONNECT_KEY; its own
        // coordinates are what the engine connects with.
        let options = options_with(
            &valid_config(),
            &[("RESTATE_CONNECT_KEY", OsStr::new("rstcloudv1_bogus"))],
        )
        .unwrap();
        assert_eq!(key_of(&options).environment_id, "env_abc123");
    }

    #[test]
    fn explicit_values_override_environment_and_empty_values_fall_back() {
        let mut config = valid_config();
        config.tunnel_name = Some(String::new());
        let options = options_with(
            &config,
            &[
                (TUNNEL_NAME_ENV, OsStr::new("from-env")),
                (ENVIRONMENT_ID_ENV, OsStr::new("invalid-env-id")),
                (CLOUD_REGION_ENV, OsStr::new("INVALID-REGION")),
                (SIGNING_PUBLIC_KEY_ENV, OsStr::new("invalid-key")),
                (TUNNEL_WORKER_ID_ENV, OsStr::new("invalid worker id")),
            ],
        )
        .unwrap();

        assert_eq!(options.name.as_deref(), Some("from-env"));
        assert_eq!(key_of(&options).environment_id, "env_abc123");
        assert_eq!(
            options.servers,
            Some(Servers::Srv(srv_name_for_region("us")))
        );
        assert_eq!(options.worker_id.as_deref(), Some("worker-test"));
    }

    #[test]
    fn operator_only_configuration_resolves() {
        let temp = TempDir::new();
        let token = temp.file("token", b"key_from_file\n");
        let values = [
            (TUNNEL_NAME_ENV, OsStr::new("greeter-5b8c7d9f4")),
            (ENVIRONMENT_ID_ENV, OsStr::new("env_abc123")),
            (CLOUD_REGION_ENV, OsStr::new("eu")),
            (SIGNING_PUBLIC_KEY_ENV, OsStr::new(SIGNING_KEY)),
            (AUTH_TOKEN_FILE_ENV, token.as_os_str()),
            (TUNNEL_WORKER_ID_ENV, OsStr::new("worker-1")),
        ];
        let options = options_with(&Config::default(), &values).unwrap();

        assert_eq!(
            options.servers,
            Some(Servers::Srv(srv_name_for_region("eu")))
        );
        assert_eq!(options.name.as_deref(), Some("greeter-5b8c7d9f4"));
        assert_eq!(options.worker_id.as_deref(), Some("worker-1"));
        assert_eq!(options.token, Some(Token::File(token.clone())));
        // The engine's preflight reads the file.
        resolve_with(&Config::default(), &values).unwrap();
    }

    #[test]
    fn cloud_injected_unprefixed_env_resolves() {
        // Mirror exactly the unprefixed variables Restate Cloud injects into a
        // deployed container, with no builder options and no RESTATE_INPROC_*.
        let options = options_with(
            &Config::default(),
            &[
                (
                    ENVIRONMENT_ID_ENV_ALIAS,
                    OsStr::new("env_201kxe0kdaynq7h1fsn2chhcbwb"),
                ),
                (AUTH_TOKEN_ENV, OsStr::new("key_from_env")),
                (TUNNEL_NAME_ENV_ALIAS, OsStr::new("my-tunnel")),
                (SIGNING_PUBLIC_KEY_ENV_ALIAS, OsStr::new(SIGNING_KEY)),
                (
                    TUNNEL_SERVERS_SRV_ENV,
                    OsStr::new("tunnel.eu.restate.cloud"),
                ),
            ],
        )
        .unwrap();

        assert_eq!(
            key_of(&options).environment_id,
            "env_201kxe0kdaynq7h1fsn2chhcbwb"
        );
        assert_eq!(options.name.as_deref(), Some("my-tunnel"));
        assert_eq!(
            options.servers,
            Some(Servers::Srv("tunnel.eu.restate.cloud".into()))
        );
        assert_eq!(options.token, Some(Token::Literal("key_from_env".into())));
    }

    #[test]
    fn inproc_env_wins_over_unprefixed_alias() {
        let mut config = valid_config();
        config.environment_id = None;
        config.tunnel_name = None;
        config.signing_public_key = None;
        let options = options_with(
            &config,
            &[
                (ENVIRONMENT_ID_ENV, OsStr::new("env_primary")),
                (ENVIRONMENT_ID_ENV_ALIAS, OsStr::new("env_alias")),
                (TUNNEL_NAME_ENV, OsStr::new("primary-name")),
                (TUNNEL_NAME_ENV_ALIAS, OsStr::new("alias-name")),
                (SIGNING_PUBLIC_KEY_ENV, OsStr::new(SIGNING_KEY)),
                (
                    SIGNING_PUBLIC_KEY_ENV_ALIAS,
                    OsStr::new("publickeyv1_bogus"),
                ),
            ],
        )
        .unwrap();
        assert_eq!(key_of(&options).environment_id, "env_primary");
        assert_eq!(options.name.as_deref(), Some("primary-name"));
    }

    #[test]
    fn tunnel_servers_srv_env_drives_discovery_and_yields_to_builder() {
        // The env SRV name is honoured when no builder discovery source is set,
        // and wins over an injected region.
        let mut config = valid_config();
        config.region = None;
        let options = options_with(
            &config,
            &[
                (
                    TUNNEL_SERVERS_SRV_ENV,
                    OsStr::new("tunnel.eu.restate.cloud"),
                ),
                (CLOUD_REGION_ENV, OsStr::new("us")),
            ],
        )
        .unwrap();
        assert_eq!(
            options.servers,
            Some(Servers::Srv("tunnel.eu.restate.cloud".into()))
        );

        // A builder region beats the env SRV name.
        let mut config = valid_config();
        let options = options_with(
            &config,
            &[(
                TUNNEL_SERVERS_SRV_ENV,
                OsStr::new("tunnel.eu.restate.cloud"),
            )],
        )
        .unwrap();
        assert_eq!(
            options.servers,
            Some(Servers::Srv(srv_name_for_region("us")))
        );

        // An invalid env SRV name is rejected like an explicit one.
        config.region = None;
        assert!(matches!(
            options_with(&config, &[(TUNNEL_SERVERS_SRV_ENV, OsStr::new("bad srv"))]),
            Err(ConfigError::InvalidSrvName(_))
        ));
    }

    #[test]
    fn explicit_discovery_suppresses_injected_region() {
        let mut config = valid_config();
        config.region = None;
        config.tunnel_servers_srv = Some("tunnel.dev.example.cloud".into());
        let options = options_with(&config, &[(CLOUD_REGION_ENV, OsStr::new("eu"))]).unwrap();
        assert_eq!(
            options.servers,
            Some(Servers::Srv("tunnel.dev.example.cloud".into()))
        );

        config.tunnel_servers_srv = None;
        config.tunnel_servers = Some(Vec::new());
        assert!(matches!(
            options_with(&config, &[(CLOUD_REGION_ENV, OsStr::new("eu"))]),
            Err(ConfigError::EmptyTunnelServers)
        ));
    }

    #[test]
    fn validates_discovery_identity_and_header_fields() {
        for region in ["US", ".us", "us.", "us..eu", "us/extra"] {
            let mut config = valid_config();
            config.region = Some(region.into());
            assert!(matches!(
                options_with(&config, &[]),
                Err(ConfigError::InvalidRegion(_))
            ));
        }

        let mut config = valid_config();
        config.environment_id = Some("abc123".into());
        assert!(matches!(
            options_with(&config, &[]),
            Err(ConfigError::InvalidEnvironmentId)
        ));

        let mut config = valid_config();
        config.tunnel_name = Some("bad/name".into());
        assert!(matches!(
            options_with(&config, &[]),
            Err(ConfigError::InvalidTunnelName)
        ));

        let mut config = valid_config();
        config.tunnel_worker_id = Some("worker id".into());
        assert!(matches!(
            options_with(&config, &[]),
            Err(ConfigError::InvalidHeaderValue("tunnel_worker_id"))
        ));

        let mut config = valid_config();
        config.signing_public_key = Some("publickeyv1_not-base58!".into());
        assert!(matches!(
            options_with(&config, &[]),
            Err(ConfigError::SigningPublicKey(_))
        ));
    }

    #[test]
    fn rejects_missing_empty_and_conflicting_configuration() {
        let mut config = valid_config();
        config.region = None;
        assert!(matches!(
            options_with(&config, &[(CLOUD_REGION_ENV, OsStr::new(""))]),
            Err(ConfigError::MissingDiscoverySource)
        ));

        let mut config = valid_config();
        config.environment_id = None;
        let error = options_with(&config, &[(ENVIRONMENT_ID_ENV, OsStr::new(""))])
            .unwrap_err()
            .to_string();
        assert!(error.contains(ENVIRONMENT_ID_ENV));

        let mut config = valid_config();
        config.auth_token = None;
        assert!(matches!(
            options_with(&config, &[(AUTH_TOKEN_FILE_ENV, OsStr::new(""))]),
            Err(ConfigError::MissingAuthToken)
        ));

        let mut config = valid_config();
        config.tunnel_servers_srv = Some("other.example".into());
        assert!(matches!(
            options_with(&config, &[]),
            Err(ConfigError::MultipleDiscoverySources)
        ));

        // The engine validates explicit server addresses.
        let mut config = valid_config();
        config.region = None;
        config.tunnel_servers = Some(vec!["good.example:9080".into(), "no-port".into()]);
        assert!(matches!(
            resolve_with(&config, &[]),
            Err(ConfigError::Engine(EngineConfigError::Servers(_)))
        ));
    }

    #[test]
    fn environment_values_receive_the_same_validation() {
        let mut config = valid_config();
        config.environment_id = None;
        assert!(matches!(
            options_with(
                &config,
                &[(ENVIRONMENT_ID_ENV, OsStr::new("not-an-environment"))]
            ),
            Err(ConfigError::InvalidEnvironmentId)
        ));

        let mut config = valid_config();
        config.tunnel_worker_id = None;
        assert!(matches!(
            options_with(&config, &[(TUNNEL_WORKER_ID_ENV, OsStr::new("worker id"))]),
            Err(ConfigError::InvalidHeaderValue("tunnel_worker_id"))
        ));

        // Without a worker id anywhere, the engine generates one.
        let options = options_with(&config, &[]).unwrap();
        assert_eq!(options.worker_id, None);
    }

    #[test]
    fn explicit_token_wins_without_touching_the_file() {
        let config = valid_config();
        let values = [(AUTH_TOKEN_FILE_ENV, OsStr::new("/does/not/exist"))];
        let options = options_with(&config, &values).unwrap();
        assert_eq!(options.token, Some(Token::Literal("key_xyz.secret".into())));
        resolve_with(&config, &values).unwrap();
    }

    #[test]
    fn auth_token_env_is_used_and_correctly_ordered() {
        // RESTATE_AUTH_TOKEN supplies a direct token when no builder token is set.
        let mut config = valid_config();
        config.auth_token = None;
        let options =
            options_with(&config, &[(AUTH_TOKEN_ENV, OsStr::new("key_from_env"))]).unwrap();
        assert_eq!(options.token, Some(Token::Literal("key_from_env".into())));

        // An explicit builder token file beats the environment token.
        let temp = TempDir::new();
        let path = temp.file("token", b"key_from_file\n");
        let mut config = valid_config();
        config.auth_token = None;
        config.auth_token_file = Some(path.clone());
        let options =
            options_with(&config, &[(AUTH_TOKEN_ENV, OsStr::new("key_from_env"))]).unwrap();
        assert_eq!(options.token, Some(Token::File(path)));

        // The direct environment token beats the token-file environment variable.
        let mut config = valid_config();
        config.auth_token = None;
        let options = options_with(
            &config,
            &[
                (AUTH_TOKEN_ENV, OsStr::new("key_from_env")),
                (AUTH_TOKEN_FILE_ENV, OsStr::new("/does/not/exist")),
            ],
        )
        .unwrap();
        assert_eq!(options.token, Some(Token::Literal("key_from_env".into())));

        // A header-unsafe environment token is rejected during preflight.
        let mut config = valid_config();
        config.auth_token = None;
        assert!(matches!(
            options_with(&config, &[(AUTH_TOKEN_ENV, OsStr::new("bad token"))]),
            Err(ConfigError::InvalidHeaderValue("auth_token"))
        ));
    }

    #[test]
    fn rejects_bad_token_files_during_preflight() {
        let temp = TempDir::new();
        let cases = [
            ("empty", b" \n".as_slice()),
            ("utf8", &[0xff, 0xfe]),
            ("header", b"token with spaces".as_slice()),
        ];
        for (name, contents) in cases {
            let mut config = valid_config();
            config.auth_token = None;
            config.auth_token_file = Some(temp.file(name, contents));
            assert!(resolve_with(&config, &[]).is_err());
        }

        let mut config = valid_config();
        config.auth_token = None;
        config.auth_token_file = Some(temp.file("large", &vec![b'x'; 65_537]));
        assert!(matches!(
            resolve_with(&config, &[]),
            Err(ConfigError::Engine(EngineConfigError::Token(
                TokenError::TooLarge { .. }
            )))
        ));

        config.auth_token_file = Some(temp.0.clone());
        assert!(matches!(
            resolve_with(&config, &[]),
            Err(ConfigError::Engine(EngineConfigError::Token(
                TokenError::NotRegularFile(_)
            )))
        ));
    }

    #[test]
    fn secret_debug_output_is_redacted() {
        let config = valid_config();
        let options = options_with(&config, &[]).unwrap();
        let engine = resolve_with(&config, &[]).unwrap();
        let output = format!("{config:?} {options:?} {engine:?}");
        assert!(!output.contains("key_xyz.secret"));
        assert!(output.contains("REDACTED"));
    }
}
