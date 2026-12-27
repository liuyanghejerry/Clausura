use std::env;
use std::fmt;

/// Documentation-only format example shown in `--help` and rejected at runtime.
pub const WEBHOOK_SECRET_PLACEHOLDER: &str = "whsec_EXAMPLE_PLACEHOLDER_REPLACE_IN_ENV";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    MissingEnv(&'static str),
    PlaceholderSecret(&'static str),
    InvalidPort(String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingEnv(name) => write!(f, "missing required environment variable {name}"),
            Self::PlaceholderSecret(name) => {
                write!(f, "{name} is still set to the example placeholder value")
            }
            Self::InvalidPort(raw) => write!(f, "invalid LISTEN_PORT value: {raw}"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ServiceConfig {
    pub database_url: String,
    pub webhook_signing_secret: String,
    pub listen_port: u16,
}

impl ServiceConfig {
    pub fn from_env() -> Result<Self, ConfigError> {
        let database_url = env::var("DATABASE_URL")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .ok_or(ConfigError::MissingEnv("DATABASE_URL"))?;

        let webhook_signing_secret = env::var("WEBHOOK_SIGNING_SECRET")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .ok_or(ConfigError::MissingEnv("WEBHOOK_SIGNING_SECRET"))?;

        if webhook_signing_secret.trim() == WEBHOOK_SECRET_PLACEHOLDER {
            return Err(ConfigError::PlaceholderSecret("WEBHOOK_SIGNING_SECRET"));
        }

        let listen_port = match env::var("LISTEN_PORT") {
            Ok(raw) if !raw.trim().is_empty() => raw
                .trim()
                .parse::<u16>()
                .map_err(|_| ConfigError::InvalidPort(raw))?,
            _ => 8080,
        };

        Ok(Self {
            database_url,
            webhook_signing_secret,
            listen_port,
        })
    }
}
