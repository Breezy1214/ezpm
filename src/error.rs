use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    Usage,
    Project,
    Tool,
    Reported(i32),
}

#[derive(Debug)]
pub struct EzpmError {
    pub kind: ErrorKind,
    pub message: String,
    pub hint: Option<String>,
    pub code: Option<&'static str>,
}

impl EzpmError {
    fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            hint: None,
            code: None,
        }
    }

    pub fn usage(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Usage, message)
    }

    pub fn project(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Project, message)
    }

    pub fn tool(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Tool, message).with_code("tool.failed")
    }

    pub fn tool_missing(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Tool, message).with_code("tool.missing")
    }

    pub fn with_code(mut self, code: &'static str) -> Self {
        self.code = Some(code);
        self
    }

    pub fn reported(message: impl Into<String>, exit_code: i32) -> Self {
        Self::new(ErrorKind::Reported(exit_code), message)
    }

    pub fn exit(exit_code: i32) -> Self {
        Self::reported(String::new(), exit_code)
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    pub fn exit_code(&self) -> i32 {
        match self.kind {
            ErrorKind::Usage => 2,
            ErrorKind::Project | ErrorKind::Tool => 1,
            ErrorKind::Reported(code) => code,
        }
    }

    pub fn kind_name(&self) -> &'static str {
        match self.kind {
            ErrorKind::Usage => "usage",
            ErrorKind::Project | ErrorKind::Reported(_) => "project",
            ErrorKind::Tool => "tool",
        }
    }
}

impl fmt::Display for EzpmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for EzpmError {}
