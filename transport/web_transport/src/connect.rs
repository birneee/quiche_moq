//! What the backend crates share to connect: errors and how a client trusts the server.

/// Why connecting or accepting failed.
#[derive(Debug)]
pub enum ConnectError {
    /// By the backend: address, TLS, QUIC, WebTransport.
    Transport(String),
    /// The MoQ setup.
    Session(moq_core_async::Error),
}

impl ConnectError {
    pub fn transport(e: impl std::fmt::Display) -> Self {
        Self::Transport(e.to_string())
    }
}

impl From<moq_core_async::Error> for ConnectError {
    fn from(e: moq_core_async::Error) -> Self {
        Self::Session(e)
    }
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(e) => write!(f, "transport: {e}"),
            Self::Session(e) => write!(f, "MoQ setup: {e}"),
        }
    }
}

impl std::error::Error for ConnectError {}

/// How a client verifies the server's certificate.
#[derive(Debug, Clone)]
pub enum Trust {
    /// By the system's root certificates.
    SystemRoots,
    /// By the certificate's SHA-256, as a browser's `serverCertificateHashes`.
    CertificateHashes(Vec<[u8; 32]>),
    /// Not at all, for tests.
    Insecure,
}

impl Trust {
    /// A certificate's SHA-256, hex encoded.
    pub fn certificate_hash(hex: &str) -> Result<Self, ConnectError> {
        let byte = |i: usize| hex.get(i..i + 2).and_then(|byte| u8::from_str_radix(byte, 16).ok());
        let hash: Option<Vec<u8>> = (0..hex.len()).step_by(2).map(byte).collect();
        let hash = hash.and_then(|hash| hash.try_into().ok()).ok_or_else(|| ConnectError::Transport(format!("not a SHA-256 in hex: {hex}")))?;
        Ok(Self::CertificateHashes(vec![hash]))
    }
}
