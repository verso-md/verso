use async_graphql::ErrorExtensions;

/// The codes in `extensions.code` of an error, as listed in `spec/api/README.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    NotFound,
    InvalidInput,
    AmbiguousRevision,
    QueryTooComplex,
    NotSupported,
    Unauthenticated,
    Forbidden,
    ReadOnly,
    Busy,
    NoRemote,
    RemoteFailed,
    DocumentFull,
    StorageFull,
    RateLimited,
}

impl ErrorCode {
    pub const ALL: &[ErrorCode] = &[
        ErrorCode::NotFound,
        ErrorCode::InvalidInput,
        ErrorCode::AmbiguousRevision,
        ErrorCode::QueryTooComplex,
        ErrorCode::NotSupported,
        ErrorCode::Unauthenticated,
        ErrorCode::Forbidden,
        ErrorCode::ReadOnly,
        ErrorCode::Busy,
        ErrorCode::NoRemote,
        ErrorCode::RemoteFailed,
        ErrorCode::DocumentFull,
        ErrorCode::StorageFull,
        ErrorCode::RateLimited,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ErrorCode::NotFound => "NOT_FOUND",
            ErrorCode::InvalidInput => "INVALID_INPUT",
            ErrorCode::AmbiguousRevision => "AMBIGUOUS_REVISION",
            ErrorCode::QueryTooComplex => "QUERY_TOO_COMPLEX",
            ErrorCode::NotSupported => "NOT_SUPPORTED",
            ErrorCode::Unauthenticated => "UNAUTHENTICATED",
            ErrorCode::Forbidden => "FORBIDDEN",
            ErrorCode::ReadOnly => "READ_ONLY",
            ErrorCode::Busy => "BUSY",
            ErrorCode::NoRemote => "NO_REMOTE",
            ErrorCode::RemoteFailed => "REMOTE_FAILED",
            ErrorCode::DocumentFull => "DOCUMENT_FULL",
            ErrorCode::StorageFull => "STORAGE_FULL",
            ErrorCode::RateLimited => "RATE_LIMITED",
        }
    }
}

/// Why a request can't be done. Clients show the message to people.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError {
    /// `None` for a failure of the server itself.
    pub code: Option<ErrorCode>,
    pub message: String,
}

impl ApiError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        ApiError {
            code: Some(code),
            message: message.into(),
        }
    }

    /// A failure of the server itself, such as a file that can't be read.
    pub fn internal(message: impl Into<String>) -> Self {
        ApiError {
            code: None,
            message: message.into(),
        }
    }

    pub(crate) fn into_graphql(self) -> async_graphql::Error {
        let error = async_graphql::Error::new(self.message);
        match self.code {
            Some(code) => error.extend_with(|_, e| e.set("code", code.as_str())),
            None => error,
        }
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ApiError {}
