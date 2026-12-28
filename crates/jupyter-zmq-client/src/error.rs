pub type Result<T> = std::result::Result<T, RuntimeError>;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RuntimeError {
    #[error("{0}")]
    DecodeError(#[from] data_encoding::DecodeError),
    #[error("Failed to get {0} directory")]
    DirNotFound(&'static str),
    #[error("Empty argv in kernelspec {kernel_name}")]
    EmptyArgv { kernel_name: String },
    #[error("Failed to execute `{command}` command")]
    CommandFailed {
        command: &'static str,
        #[source]
        source: std::io::Error,
    },
    #[error("Jupyter command failed with status: {0:?}")]
    JupyterCommandFailed(std::process::ExitStatus),
    #[error("Insufficient message parts {0}")]
    InsufficientMessageParts(usize),
    #[error("{0}")]
    IoError(#[from] std::io::Error),
    #[error("Missing delimiter")]
    MissingDelimiter,
    #[error("Missing hmac")]
    MissingHmac,
    #[error("Error deserializing content for msg_type `{msg_type}`: {source}")]
    ParseError {
        msg_type: String,
        #[source]
        source: serde_json::Error,
    },
    #[cfg(feature = "ring")]
    #[error("{0}")]
    VerifyError(ring::error::Unspecified),
    #[cfg(all(feature = "aws-lc-rs", not(feature = "ring")))]
    #[error("{0}")]
    VerifyError(aws_lc_rs::error::Unspecified),
    #[error("{0}")]
    SerdeError(#[from] serde_json::Error),
    #[error("{0}")]
    ZmqError(#[from] ZmqError),
    #[error("{0}")]
    ZmqMessageError(String),
    #[error(
        "Kernel '{name}' not found. Available kernels: {available:?}. Searched: {searched_paths:?}"
    )]
    KernelNotFound {
        name: String,
        available: Vec<String>,
        searched_paths: Vec<std::path::PathBuf>,
    },
    #[error("Failed to extract kernel id from connection file {path}")]
    KernelIdMissing { path: String },
    #[error("Kernel shutdown failed: {details}")]
    KernelShutdownFailed { details: String },
}

/// What went wrong on a ZeroMQ socket.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ZmqError {
    /// The kernel did not bind its socket in time.
    #[error("Connect timed out after {0:?}")]
    ConnectTimeout(std::time::Duration),
    /// The kernel, or the client that a message is for, is gone.
    #[error("Not connected to the peer")]
    NotConnected,
    #[error("Invalid peer identity: must be less than 256 bytes in length")]
    PeerIdentity,
    /// An invalid endpoint, or a port that is in use, for example.
    #[error(transparent)]
    Transport(Box<dyn std::error::Error + Send + Sync>),
}
