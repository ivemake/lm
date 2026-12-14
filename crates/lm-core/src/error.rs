use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Message(String),

    #[error("no lm context found (run `lm init` first)")]
    NoContext,

    #[error(
        "no current session; run `lm sessions` and pass `--session UUID` to use a saved conversation"
    )]
    NoCurrentSession,

    #[error(
        "no model configured; pass `--model <provider>/<model>`, run `lm config set model <provider>/<model>`, or run `lm config --global set model <provider>/<model>`"
    )]
    ModelNotConfigured,

    #[error("invalid configuration in {path}: {source}")]
    InvalidConfig {
        path: PathBuf,
        source: toml::de::Error,
    },

    #[error("invalid sandbox configuration in {path}: {message}")]
    InvalidSandboxConfig { path: PathBuf, message: String },

    #[error("sandbox failed: {0}")]
    Sandbox(String),

    #[error("invalid session log {path}: {message}")]
    InvalidSession { path: PathBuf, message: String },

    #[error("unsupported format in {path}: {message}")]
    UnsupportedSessionFormat { path: PathBuf, message: String },

    #[error("{action} {path}: {source}")]
    Io {
        action: &'static str,
        path: PathBuf,
        source: std::io::Error,
    },

    #[error("agent failed: {0}")]
    Agent(String),

    #[error("interrupted")]
    Interrupted,
}

impl Error {
    pub fn io(action: &'static str, path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            action,
            path: path.into(),
            source,
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;
