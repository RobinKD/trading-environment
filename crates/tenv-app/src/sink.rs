//! Where panels send their commands: the backend handle in the app, a recorder in tests.

use tenv_core::{BackendHandle, Command, RequestId};

/// Allocates request ids and forwards commands to the backend.
pub trait CommandSink {
    fn next_id(&self) -> RequestId;
    /// Sends a command. A stopped backend is logged, not fatal: the UI keeps running and shows
    /// the connection state.
    fn send(&self, command: Command);
}

impl CommandSink for BackendHandle {
    fn next_id(&self) -> RequestId {
        self.next_request_id()
    }

    fn send(&self, command: Command) {
        if let Err(e) = BackendHandle::send(self, command) {
            tracing::warn!("command not delivered: {e}");
        }
    }
}

/// Records commands (tests).
#[cfg(test)]
#[derive(Debug, Default)]
pub struct Recorder {
    pub next: std::cell::Cell<u64>,
    pub commands: std::cell::RefCell<Vec<Command>>,
}

#[cfg(test)]
impl Recorder {
    pub fn take(&self) -> Vec<Command> {
        std::mem::take(&mut *self.commands.borrow_mut())
    }
}

#[cfg(test)]
impl CommandSink for Recorder {
    fn next_id(&self) -> RequestId {
        let n = self.next.get() + 1;
        self.next.set(n);
        RequestId(n)
    }

    fn send(&self, command: Command) {
        self.commands.borrow_mut().push(command);
    }
}
