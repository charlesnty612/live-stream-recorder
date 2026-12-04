use nom::Needed;
use std::io;
use thiserror::Error;
use tokio::time::error::Elapsed;

#[derive(Error, Debug)]
pub enum Error {
    #[error("{0}")]
    Custom(String),

    #[error(transparent)]
    ElapsedError(#[from] Elapsed),

    #[error(transparent)]
    IOError(#[from] io::Error),

    #[error(transparent)]
    ReqwestError(#[from] reqwest::Error),

    #[error(transparent)]
    UrlParseError(#[from] url::ParseError),

    #[error("Parsing {0} requires {1:?} bytes/chars.")]
    NomIncomplete(String, Needed),

    #[error(transparent)]
    SerdeJson(#[from] serde_json::Error),
}

pub type Result<T> = core::result::Result<T, Error>;

impl Error {
    /// 这一层是否是 `io::Error`。
    ///
    /// `#[error(transparent)]` 会把 `source()` 直接转发给内部错误，链上因此看不到
    /// `io::Error` 这一帧，需要先匹配枚举变体。
    pub fn as_io_error(&self) -> Option<&io::Error> {
        match self {
            Error::IOError(error) => Some(error),
            _ => None,
        }
    }
}
