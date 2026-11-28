use serde::Serialize;
use thiserror::Error;

pub const SIGN_IN_HINT: &str = "Sign in to Gemini in the app window (the driver cannot enter your password), then run \"gemini-app-driver login\" or retry.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum AuthState {
    SignedIn,
    SignInRequired,
    Unknown,
    Unreachable,
}

impl AuthState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::SignedIn => "signed-in",
            Self::SignInRequired => "sign-in-required",
            Self::Unknown => "unknown",
            Self::Unreachable => "unreachable",
        }
    }
}

#[derive(Debug, Error)]
pub enum DriverError {
    #[error("{message}")]
    AuthRequired {
        message: String,
        code: &'static str,
        state: AuthState,
        url: Option<String>,
    },

    #[error("{0}")]
    NotInstalled(String),

    #[error("{0}")]
    Guard(String),

    #[error("{0}")]
    Process(String),

    #[error("{0}")]
    RateLimited(String),

    #[error("{0}")]
    Busy(String),

    #[error("{0}")]
    InvalidInput(String),

    #[error("{0}")]
    Timeout(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[cfg(windows)]
    #[error("Windows API error: {0}")]
    Windows(#[from] windows::core::Error),

    #[error("{0}")]
    Other(String),
}

impl DriverError {
    pub fn sign_in_required(message: impl Into<String>, url: Option<String>) -> Self {
        Self::AuthRequired {
            message: message.into(),
            code: "SIGN_IN_REQUIRED",
            state: AuthState::SignInRequired,
            url,
        }
    }

    pub fn code(&self) -> Option<&'static str> {
        match self {
            Self::AuthRequired { code, .. } => Some(code),
            _ => None,
        }
    }
}

pub type Result<T> = std::result::Result<T, DriverError>;
