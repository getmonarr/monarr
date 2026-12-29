//! Restore the caller's original terminal state on success and on read errors.
#[cfg(unix)]
use rustix::termios::{self, LocalModes, OptionalActions, Termios};

pub(crate) struct EchoGuard {
    #[cfg(unix)]
    original: Termios,
}

impl EchoGuard {
    #[cfg(unix)]
    pub(crate) fn hide() -> std::io::Result<Self> {
        let stdin = std::io::stdin();
        let original = termios::tcgetattr(&stdin)?;
        let mut hidden = original.clone();
        hidden
            .local_modes
            .remove(LocalModes::ECHO | LocalModes::ECHONL);
        termios::tcsetattr(&stdin, OptionalActions::Now, &hidden)?;
        Ok(Self { original })
    }

    #[cfg(not(unix))]
    pub(crate) fn hide() -> std::io::Result<Self> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

#[cfg(unix)]
impl Drop for EchoGuard {
    fn drop(&mut self) {
        let _ = termios::tcsetattr(std::io::stdin(), OptionalActions::Now, &self.original);
        eprintln!();
    }
}
