#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("crypto failure")]
    Crypto,
    #[error("bad friend string: {0}")]
    FriendString(&'static str),
    #[error("friend string expired")]
    Expired,
    #[error("message too large for a storage provider ({0} bytes)")]
    TooLargeForMailbox(usize),
    #[error("replay or too many skipped messages")]
    Replay,
    #[error("invalid image: {0}")]
    Image(&'static str),
    #[error("serialization: {0}")]
    Serde(String),
    #[error("{0}")]
    NotAllowed(&'static str),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}
pub type Result<T> = std::result::Result<T, Error>;
impl From<postcard::Error> for Error {
    fn from(e: postcard::Error) -> Self { Error::Serde(e.to_string()) }
}
