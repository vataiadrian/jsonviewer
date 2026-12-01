use std::fmt;

/// Engine-level errors. Parse errors do NOT belong here: they are data ([`ParseError`]),
/// not exceptions.
#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid configuration: {0}")]
    Config(&'static str),
    #[error("indexing cancelled")]
    Cancelled,
    #[error("internal error: {0}")]
    Internal(String),
    #[error("offset is outside the file: {0}")]
    OutOfRange(u64),
}

/// Location and kind of a syntax error. Line/column is computed lazily from the skeleton's
/// line table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParseError {
    pub offset: u64,
    pub kind: ErrorKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    UnexpectedChar,
    UnexpectedClose,
    MismatchedClose,
    MissingComma,
    MissingColon,
    ExpectedKey,
    ExpectedValue,
    TrailingComma,
    UnterminatedString,
    UnterminatedLine,
    UnexpectedEof,
    InvalidEscape,
    ControlCharInString,
    InvalidNumber,
    InvalidLiteral,
    MultipleValuesOnLine,
}

impl ErrorKind {
    pub fn message(self) -> &'static str {
        match self {
            Self::UnexpectedChar => "unexpected character",
            Self::UnexpectedClose => "unexpected closing bracket",
            Self::MismatchedClose => "mismatched closing bracket",
            Self::MissingComma => "missing comma",
            Self::MissingColon => "missing colon",
            Self::ExpectedKey => "expected key (string)",
            Self::ExpectedValue => "expected value",
            Self::TrailingComma => "trailing comma before closing bracket",
            Self::UnterminatedString => "unterminated string",
            Self::UnterminatedLine => "line ends with an unclosed container",
            Self::UnexpectedEof => "unexpected end of file (truncated file)",
            Self::InvalidEscape => "invalid escape sequence",
            Self::ControlCharInString => "control character in string",
            Self::InvalidNumber => "invalid number",
            Self::InvalidLiteral => "invalid literal",
            Self::MultipleValuesOnLine => "multiple values on one NDJSON line",
        }
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (byte {})", self.kind.message(), self.offset)
    }
}
