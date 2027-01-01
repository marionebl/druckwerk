//! One error type for the hub: the HTTP status and the text that the answer carries.
use std::fmt;

pub type Res<T> = Result<T, Fail>;

#[derive(Clone, Debug, PartialEq)]
pub struct Fail {
    pub status: u16,
    pub text: String,
}

impl Fail {
    pub fn new(status: u16, text: impl Into<String>) -> Self {
        Fail { status, text: text.into() }
    }

    /// The request is wrong (400).
    pub fn bad(text: impl Into<String>) -> Self {
        Fail::new(400, text)
    }

    /// An access rule refuses it (403); the text names the rule.
    pub fn rule(text: &str) -> Self {
        Fail::new(403, format!("rule: {text}"))
    }

    pub fn missing(text: impl Into<String>) -> Self {
        Fail::new(404, text)
    }

    /// The queue's state does not allow it (409).
    pub fn conflict(text: impl Into<String>) -> Self {
        Fail::new(409, text)
    }
}

/// A disk error: the details go to the log, as they say nothing to the person.
impl From<std::io::Error> for Fail {
    fn from(e: std::io::Error) -> Self {
        super::store::log(&format!("disk: {e}"));
        Fail::new(500, "internal error")
    }
}

impl fmt::Display for Fail {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.text)
    }
}
