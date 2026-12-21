//! Leaving a call: it ends at once, even while the app still holds a handle
//! to it.
//!
//! The app's audio engine sends voice through a clone of the [`Call`], and
//! the call's sink reaches that engine, so the call could outlive leaving.
//! Its tick then dialed everyone again and its engine kept sending: friends
//! went on hearing someone who had left.

use super::*;

impl Node {
    /// Leaves the current call, if any.
    pub fn leave_call(&self) {
        let Some(server) = self.end_call() else {
            return;
        };
        // Signed now, while the server's topic is still there: leaving or
        // losing the server closes it right after this.
        let goodbye = self.presence_announcement(server, false);
        let node = self.clone();
        self.inner.rt.spawn(async move {
            if let Some(goodbye) = goodbye {
                goodbye.send().await;
            }
            node.emit_presence(server);
        });
    }

    /// Ends our call here because we joined one on another of our devices.
    /// Says no goodbye: to friends in it we're the same person, still there.
    pub(crate) fn move_call_away(&self) {
        let Some(server) = self.end_call() else {
            return;
        };
        let _ = self
            .inner
            .events
            .send(Event::Call(CallEvent::Moved { server }));
        self.emit_presence(server);
    }

    /// Stops the current call, if any, and returns its server.
    fn end_call(&self) -> Option<ServerId> {
        let call = self.inner.call.lock().unwrap().take()?;
        call.end();
        Some(call.server)
    }
}

impl CallState {
    /// Says goodbye to everyone and stops the call's tasks, so nothing goes
    /// out or comes back over it.
    fn end(&self) {
        self.ended.store(true, Ordering::Relaxed);
        self.tasks.lock().unwrap().clear();
        let links: Vec<_> = self.links.lock().unwrap().drain().collect();
        for (_, link) in &links {
            link.shared.conn.close(CLOSE_BYE.into(), b"bye");
        }
        // Dropping each link stops its tasks.
        drop(links);
        self.dialing.lock().unwrap().clear();
    }
}

impl Call {
    /// Whether the call still runs: false once we left it.
    #[cfg(test)]
    pub(crate) fn is_live(&self) -> bool {
        !self.0.ended.load(Ordering::Relaxed)
    }
}
