//! Errors from the application layer.

use http_studio_domain::DomainError;

/// The error a use case returns.
///
/// It wraps domain errors and adds the failure modes that belong to
/// orchestration: not finding something, or an adapter failing. Adapters
/// convert their concrete errors (`std::io::Error`, `reqwest::Error`…) into
/// these variants, which is how the application layer avoids depending on their
/// types.
#[derive(Debug, thiserror::Error)]
pub enum ApplicationError {
    /// A business rule was broken (an undefined variable, an invalid URL…).
    #[error(transparent)]
    Domain(#[from] DomainError),

    /// No request with that identifier exists in the workspace.
    #[error("no request named `{id}`")]
    RequestNotFound {
        /// The identifier that was asked for.
        id: String,
    },

    /// The requested environment does not exist.
    #[error("no environment named `{name}`")]
    EnvironmentNotFound {
        /// The name that was asked for.
        name: String,
    },

    /// A repository could not read or make sense of the workspace.
    #[error("storage error: {message}")]
    Repository {
        /// The failure's detail, already formatted by the adapter.
        message: String,
    },

    /// A document could not be read as the format it was taken for.
    ///
    /// Separate from [`ApplicationError::Repository`] because the file was read
    /// perfectly well: what failed is that its contents are not that format,
    /// and saying so without naming the format sends the reader looking at
    /// their disk.
    #[error("not a valid {format} document: {message}")]
    Import {
        /// The format it was being read as (`curl`, `OpenAPI`…).
        format: String,
        /// The failure's detail, already formatted by the importer.
        message: String,
    },

    /// A request this one reads its values from did not succeed.
    #[error("`{id}` has to run first and failed: {message}")]
    Dependency {
        /// The identifier of the request that failed.
        id: String,
        /// The failure's detail.
        message: String,
    },

    /// The transport could not complete the request (DNS, TLS, timeout…).
    #[error("transport error: {message}")]
    Transport {
        /// The failure's detail, already formatted by the adapter.
        message: String,
    },
}

impl ApplicationError {
    /// Shorthand for adapters building a repository error.
    pub fn repository(message: impl std::fmt::Display) -> Self {
        Self::Repository {
            message: message.to_string(),
        }
    }

    /// Shorthand for importers building a format error.
    pub fn import(format: impl Into<String>, message: impl std::fmt::Display) -> Self {
        Self::Import {
            format: format.into(),
            message: message.to_string(),
        }
    }

    /// Shorthand for the failure of a request another one depends on.
    pub fn dependency(id: impl std::fmt::Display, message: impl std::fmt::Display) -> Self {
        Self::Dependency {
            id: id.to_string(),
            message: message.to_string(),
        }
    }

    /// Shorthand for adapters building a transport error.
    pub fn transport(message: impl std::fmt::Display) -> Self {
        Self::Transport {
            message: message.to_string(),
        }
    }
}
