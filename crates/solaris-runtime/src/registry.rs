use super::SessionRuntime;
/// Application lifetime owner of loaded sessions and their independent jobs.
#[derive(Default)]
pub struct Runtime {
    stopped: std::sync::atomic::AtomicBool,
    jobs: solaris_agent::Jobs,
    sessions: std::sync::Mutex<std::collections::HashMap<String, SessionRuntime>>,
}
impl Runtime {
    pub fn open(
        &self,
        mut agent: solaris_agent::Agent,
    ) -> Result<SessionRuntime, solaris_agent::StoreError> {
        let mut sessions = self.sessions.lock().unwrap_or_else(|p| p.into_inner());
        if self.stopped.load(std::sync::atomic::Ordering::Acquire) {
            return Err(solaris_agent::StoreError::Invalid(
                "application runtime stopped".into(),
            ));
        }
        let id = agent.session_id();
        if let Some(session) = Self::find(&sessions, &id) {
            return Ok(session.clone());
        }
        agent.install_jobs(self.jobs.clone())?;
        let session = SessionRuntime::new(agent);
        sessions.insert(id, session.clone());
        Ok(session)
    }
    fn find<'a>(
        sessions: &'a std::collections::HashMap<String, SessionRuntime>,
        id: &str,
    ) -> Option<&'a SessionRuntime> {
        // Attaching a journal after open changes the visible ID while the
        // registry retains the original key. Avoid cloning full snapshots.
        sessions
            .get(id)
            .filter(|session| session.has_id(id))
            .or_else(|| sessions.values().find(|session| session.has_id(id)))
    }

    pub fn session(&self, id: &str) -> Option<SessionRuntime> {
        let sessions = self.sessions.lock().unwrap_or_else(|p| p.into_inner());
        Self::find(&sessions, id).cloned()
    }
    /// Stop and remove a loaded session from this runtime, releasing its lease
    /// and in-memory event buffer.
    pub fn close(&self, id: &str) -> bool {
        let removed = {
            let mut sessions = self.sessions.lock().unwrap_or_else(|p| p.into_inner());
            sessions.remove(id).or_else(|| {
                let key = sessions
                    .iter()
                    .find(|(_, session)| session.has_id(id))?
                    .0
                    .clone();
                sessions.remove(&key)
            })
        };
        if let Some(session) = removed {
            session.shutdown();
            true
        } else {
            false
        }
    }
    pub fn jobs(&self) -> solaris_agent::Jobs {
        self.jobs.clone()
    }
    pub fn shutdown(&self) {
        self.stopped
            .store(true, std::sync::atomic::Ordering::Release);
        for session in self
            .sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
        {
            session.shutdown();
        }
        self.jobs.shutdown();
    }
}
impl Drop for Runtime {
    fn drop(&mut self) {
        self.shutdown();
    }
}
