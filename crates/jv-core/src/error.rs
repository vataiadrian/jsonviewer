use std::fmt;

/// Engine-level errors. Parse errors do NOT belong here: they are data ([`ParseError`]),
/// not exceptions.
#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    #[error("I/O hiba: {0}")]
    Io(#[from] std::io::Error),
    #[error("érvénytelen konfiguráció: {0}")]
    Config(&'static str),
    #[error("indexelés megszakítva")]
    Cancelled,
    #[error("belső hiba: {0}")]
    Internal(String),
    #[error("az eltolás a fájlon kívül esik: {0}")]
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
            Self::UnexpectedChar => "váratlan karakter",
            Self::UnexpectedClose => "váratlan záró zárójel",
            Self::MismatchedClose => "nem egyező záró zárójel",
            Self::MissingComma => "hiányzó vessző",
            Self::MissingColon => "hiányzó kettőspont",
            Self::ExpectedKey => "kulcs (string) várt",
            Self::ExpectedValue => "érték várt",
            Self::TrailingComma => "felesleges vessző a záró zárójel előtt",
            Self::UnterminatedString => "lezáratlan string",
            Self::UnterminatedLine => "a sor lezáratlan konténerrel ér véget",
            Self::UnexpectedEof => "váratlan fájlvég (csonka fájl)",
            Self::InvalidEscape => "érvénytelen escape-szekvencia",
            Self::ControlCharInString => "vezérlőkarakter stringben",
            Self::InvalidNumber => "érvénytelen szám",
            Self::InvalidLiteral => "érvénytelen literál",
            Self::MultipleValuesOnLine => "több érték egy NDJSON-sorban",
        }
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (bájt {})", self.kind.message(), self.offset)
    }
}
