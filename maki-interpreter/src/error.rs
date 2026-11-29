#[derive(Debug, thiserror::Error)]
pub enum InterpreterError {
    #[error("parse error: {0}")]
    Parse(String),
    #[error("runtime error: {0}")]
    Runtime(String),
    /// Reads like any runtime error, but the session lost its globals to it.
    #[error("runtime error: {0}")]
    OutOfMemory(String),
    #[error("tool call failed: {tool}: {message}")]
    ToolCall { tool: String, message: String },
    #[error("file write failed: {0}")]
    FileWrite(String),
    #[error("sandboxed: {0}")]
    Sandboxed(String),
}
