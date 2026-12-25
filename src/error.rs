//! The error type of the whole crate: a JS `Error` with the fields Node and the sample hang on one
//! (`src/types.js` CodedError). Code decides on `code`, `name` and `cause`, and prints `message`, so both keep
//! the spelling Node gives them.

use std::borrow::Cow;
use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::ops::{Deref, DerefMut};

use serde_json::{Map, Value};

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// A cheap-to-move error; the fields are read and set directly through `Deref`: `err.code`, `err.message`.
#[derive(Clone, PartialEq)]
pub struct Error(Box<Inner>);

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Inner {
    /// `err.name`: `Error`, `TypeError`, `AbortError`, `TimeoutError`, `ConfigOpError`…
    pub name: Cow<'static, str>,
    pub message: String,
    /// An errno name such as `ECONNRESET`, or one of the `TEAMCLAUDE_*` codes.
    pub code: Option<Cow<'static, str>>,
    /// The HTTP status a refused request was answered with.
    pub status: Option<u16>,
    /// Whether that status came from a teamclaude control plane.
    pub answered: bool,
    pub cause: Option<Error>,
    /// The per-address reasons of an AggregateError.
    pub errors: Vec<Error>,
    /// Set by `Error::exit`: the message was printed, the process ends with this code.
    pub exit_code: Option<i32>,
    /// Any further property the sample sets with `Object.assign(err, …)`.
    pub extra: Map<String, Value>,
}

impl Deref for Error {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        &self.0
    }
}

impl DerefMut for Error {
    fn deref_mut(&mut self) -> &mut Inner {
        &mut self.0
    }
}

impl Error {
    /// `new Error(message)`.
    pub fn new(message: impl Into<String>) -> Self {
        Self(Box::new(Inner { name: "Error".into(), message: message.into(), ..Inner::default() }))
    }

    /// An error with a `code`.
    pub fn coded(code: impl Into<Cow<'static, str>>, message: impl Into<String>) -> Self {
        Self::new(message).with_code(code)
    }

    /// `new TypeError(message)`.
    pub fn type_error(message: impl Into<String>) -> Self {
        Self::new(message).with_name("TypeError")
    }

    pub fn with_name(mut self, name: impl Into<Cow<'static, str>>) -> Self {
        self.name = name.into();
        self
    }

    pub fn with_code(mut self, code: impl Into<Cow<'static, str>>) -> Self {
        self.code = Some(code.into());
        self
    }

    pub fn with_status(mut self, status: u16) -> Self {
        self.status = Some(status);
        self
    }

    pub fn with_cause(mut self, cause: Error) -> Self {
        self.cause = Some(cause);
        self
    }

    /// `err.code`, as a plain string.
    pub fn code(&self) -> Option<&str> {
        self.code.as_deref()
    }

    /// `err.code === code`.
    pub fn is(&self, code: &str) -> bool {
        self.code() == Some(code)
    }

    /// `process.exit(code)` from inside a function that returns a `Result`: a CLI command passes it on with `?`.
    /// Whatever there was to say has been printed.
    pub fn exit(code: i32) -> Self {
        let mut err = Self::new(format!("exit {code}"));
        err.exit_code = Some(code);
        err
    }

    /// What `controller.abort()` without a reason rejects with.
    pub fn abort() -> Self {
        Self::new("This operation was aborted").with_name("AbortError")
    }

    /// What `AbortSignal.timeout()` rejects with.
    pub fn timeout() -> Self {
        Self::new("The operation was aborted due to timeout").with_name("TimeoutError")
    }

    /// All addresses of a host failed: empty message, the reasons in `errors`, the first one's code.
    pub fn aggregate(errors: Vec<Error>) -> Self {
        let mut err = Self::new("").with_name("AggregateError");
        err.code = errors.first().and_then(|e| e.code.clone());
        err.errors = errors;
        err
    }

    /// A failed system call without a path or address: `read ECONNRESET`.
    pub fn syscall(syscall: &str, err: &io::Error) -> Self {
        let code = errno_code(err);
        Self::coded(code, format!("{syscall} {code}"))
    }

    /// A failed connect: `connect ECONNREFUSED 127.0.0.1:1`.
    pub fn connect(addr: SocketAddr, err: &io::Error) -> Self {
        let code = errno_code(err);
        Self::coded(code, format!("connect {code} {}:{}", addr.ip(), addr.port()))
    }

    /// A failed file operation: `ENOENT: no such file or directory, open '/x'`. `syscall` is Node's name for
    /// it (`open`, `rename`, `unlink`, `mkdir`, `scandir`…).
    pub fn fs(syscall: &str, path: impl AsRef<std::path::Path>, err: &io::Error) -> Self {
        let code = errno_code(err);
        Self::coded(code, format!("{code}: {}, {syscall} '{}'", errno_text(err), path.as_ref().display()))
    }

    /// What `err.stack` starts with; there are no frames to add.
    pub fn stack(&self) -> String {
        let mut out =
            if self.message.is_empty() { self.name.to_string() } else { format!("{}: {}", self.name, self.message) };
        if let Some(cause) = &self.cause {
            out.push_str("\n  [cause]: ");
            out.push_str(&cause.stack());
        }
        out
    }
}

/// `String(err)` is `err.stack`'s first line in JS; what the sample prints is `err.message`, so that is Display.
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {:?}", self.name, self.message)?;
        if let Some(code) = &self.code {
            write!(f, " ({code})")?;
        }
        if !self.errors.is_empty() {
            write!(f, " {:?}", self.errors)?;
        }
        if let Some(cause) = &self.cause {
            write!(f, " cause: {cause:?}")?;
        }
        Ok(())
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.cause.as_ref().map(|c| c as _)
    }
}

/// An io error on an open socket or stream. One made by `Error::into_io` comes back as it was.
impl From<io::Error> for Error {
    fn from(err: io::Error) -> Self {
        match err.get_ref().and_then(|inner| inner.downcast_ref::<Error>()) {
            Some(own) => own.clone(),
            None if err.raw_os_error().is_some() => Error::syscall("read", &err),
            None => Error::coded(errno_code(&err), err.to_string()),
        }
    }
}

impl Error {
    /// Carry this error through an API that only takes `io::Error`.
    pub fn into_io(self) -> io::Error {
        io::Error::other(self)
    }
}

/// Errno values of Linux on every architecture this is built for, with libuv's name and text.
const ERRNO: &[(i32, &str, &str)] = &[
    (1, "EPERM", "operation not permitted"),
    (2, "ENOENT", "no such file or directory"),
    (3, "ESRCH", "no such process"),
    (4, "EINTR", "interrupted system call"),
    (5, "EIO", "i/o error"),
    (7, "E2BIG", "argument list too long"),
    (9, "EBADF", "bad file descriptor"),
    (11, "EAGAIN", "resource temporarily unavailable"),
    (12, "ENOMEM", "not enough memory"),
    (13, "EACCES", "permission denied"),
    (16, "EBUSY", "resource busy or locked"),
    (17, "EEXIST", "file already exists"),
    (18, "EXDEV", "cross-device link not permitted"),
    (19, "ENODEV", "no such device"),
    (20, "ENOTDIR", "not a directory"),
    (21, "EISDIR", "illegal operation on a directory"),
    (22, "EINVAL", "invalid argument"),
    (23, "ENFILE", "file table overflow"),
    (24, "EMFILE", "too many open files"),
    (26, "ETXTBSY", "text file is busy"),
    (27, "EFBIG", "file too large"),
    (28, "ENOSPC", "no space left on device"),
    (30, "EROFS", "read-only file system"),
    (31, "EMLINK", "too many links"),
    (32, "EPIPE", "broken pipe"),
    (36, "ENAMETOOLONG", "name too long"),
    (38, "ENOSYS", "function not implemented"),
    (39, "ENOTEMPTY", "directory not empty"),
    (40, "ELOOP", "too many symbolic links encountered"),
    (71, "EPROTO", "protocol error"),
    (92, "ENOPROTOOPT", "protocol not available"),
    (95, "ENOTSUP", "operation not supported on socket"),
    (97, "EAFNOSUPPORT", "address family not supported"),
    (98, "EADDRINUSE", "address already in use"),
    (99, "EADDRNOTAVAIL", "address not available"),
    (100, "ENETDOWN", "network is down"),
    (101, "ENETUNREACH", "network is unreachable"),
    (103, "ECONNABORTED", "software caused connection abort"),
    (104, "ECONNRESET", "connection reset by peer"),
    (105, "ENOBUFS", "no buffer space available"),
    (107, "ENOTCONN", "socket is not connected"),
    (110, "ETIMEDOUT", "connection timed out"),
    (111, "ECONNREFUSED", "connection refused"),
    (112, "EHOSTDOWN", "host is down"),
    (113, "EHOSTUNREACH", "host is unreachable"),
    (122, "EDQUOT", "disk quota exceeded"),
];

/// The errno name of an io error, `EIO` when it carries none.
pub fn errno_code(err: &io::Error) -> &'static str {
    if let Some(raw) = err.raw_os_error() {
        return ERRNO.iter().find(|(n, ..)| *n == raw).map_or("UNKNOWN", |(_, code, _)| code);
    }
    match err.kind() {
        io::ErrorKind::NotFound => "ENOENT",
        io::ErrorKind::PermissionDenied => "EACCES",
        io::ErrorKind::ConnectionRefused => "ECONNREFUSED",
        io::ErrorKind::ConnectionReset | io::ErrorKind::UnexpectedEof => "ECONNRESET",
        io::ErrorKind::BrokenPipe | io::ErrorKind::WriteZero => "EPIPE",
        io::ErrorKind::AlreadyExists => "EEXIST",
        io::ErrorKind::TimedOut => "ETIMEDOUT",
        io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData => "EINVAL",
        _ => "EIO",
    }
}

fn errno_text(err: &io::Error) -> String {
    err.raw_os_error()
        .and_then(|raw| ERRNO.iter().find(|(n, ..)| *n == raw))
        .map_or_else(|| err.to_string(), |(.., text)| (*text).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_spellings() {
        let refused = io::Error::from_raw_os_error(111);
        let err = Error::connect("127.0.0.1:1".parse().unwrap(), &refused);
        assert_eq!((err.code(), err.message.as_str()), (Some("ECONNREFUSED"), "connect ECONNREFUSED 127.0.0.1:1"));
        let err = Error::connect("[::1]:1".parse().unwrap(), &refused);
        assert_eq!(err.message, "connect ECONNREFUSED ::1:1");
        let missing = std::fs::read("/nonexistent/x").unwrap_err();
        assert_eq!(
            Error::fs("open", "/nonexistent/x", &missing).message,
            "ENOENT: no such file or directory, open '/nonexistent/x'"
        );
        assert_eq!(Error::from(io::Error::from_raw_os_error(104)).message, "read ECONNRESET");
    }

    #[test]
    fn own_errors_survive_io_error() {
        let err = Error::coded("X", "boom").with_cause(Error::new("why"));
        assert_eq!(Error::from(err.clone().into_io()), err);
        assert_eq!(err.stack(), "Error: boom\n  [cause]: Error: why");
    }

    #[test]
    fn aggregate_takes_the_first_code() {
        let err = Error::aggregate(vec![Error::coded("A", "a"), Error::coded("B", "b")]);
        assert_eq!((err.code(), err.message.as_str(), err.errors.len()), (Some("A"), "", 2));
    }
}
