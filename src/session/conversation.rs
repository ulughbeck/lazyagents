//! The first segment is also the conversation's advisory lock. It is never
//! replaced by index rebuilds and new segments cannot change its identity.
use super::*;

pub struct Conversation {
    pub id: String,
    legacy_resume_id: Option<String>,
    lock: Option<File>,
    segment: u64,
}

impl Drop for Conversation {
    fn drop(&mut self) {
        // A concurrently forked child can retain a copy of the file descriptor
        // until exec. Release the lock as soon as the conversation closes.
        if let Some(file) = &self.lock {
            let _ = file.unlock();
        }
    }
}

pub struct Continuation {
    pub native: Option<String>,
    pub instruction_hash: Option<String>,
    pub settings: Option<crate::config::ModelSettings>,
    pub missed: Vec<(PathBuf, String)>,
    pub turns: usize,
    pub stale: bool,
}

impl Conversation {
    pub fn new() -> Self {
        Self {
            id: Uuid::now_v7().to_string(),
            legacy_resume_id: None,
            lock: None,
            segment: 0,
        }
    }

    pub fn open(directory: &Path, id: String) -> Result<Self> {
        let index = Index::load(directory)?;
        let logs = index.segments(&id);
        let (anchor, first) = logs.first().context("conversation no longer exists")?;
        // Older local IDs have a harness prefix. Use the original UUID for
        // terminal restore only when it resolves to this exact conversation.
        let legacy_resume_id = (first.legacy
            && Uuid::parse_str(&first.native).is_ok()
            && index.resolve(&first.native).is_ok_and(|found| found == id))
        .then(|| first.native.clone());
        let lock = File::open(directory.join(anchor))?;
        lock.try_lock()
            .context("conversation is open in another terminal")?;
        // A previous writer may have closed between lookup and locking.
        let segment = Index::load(directory)?
            .segments(&id)
            .last()
            .context("conversation no longer exists")?
            .1
            .segment;
        Ok(Self {
            id,
            legacy_resume_id,
            lock: Some(lock),
            segment,
        })
    }

    pub fn has_log(&self) -> bool {
        self.lock.is_some()
    }

    pub fn resume_id(&self) -> &str {
        self.legacy_resume_id.as_deref().unwrap_or(&self.id)
    }

    /// A segment belongs to exactly one native session. Its last confirmed
    /// turn is a boundary: only segments after it need to be handed over.
    pub fn plan(&self, directory: &Path, target: &str, fresh: bool) -> Result<Continuation> {
        let mut plan = Continuation {
            native: None,
            instruction_hash: None,
            settings: None,
            missed: Vec::new(),
            turns: 0,
            stale: false,
        };
        if !self.has_log() {
            return Ok(plan);
        }
        let index = Index::load(directory)?;
        let logs = index.segments(&self.id);
        let mut boundary = 0;
        for (i, (_, log)) in logs.iter().enumerate() {
            if log.harness == target {
                if let Some(settings) = &log.settings {
                    plan.settings = Some(settings.clone());
                }
                if log.uncertain {
                    plan.stale = true;
                    plan.native = None;
                } else if !log.deferred && (log.turns > 0 || log.legacy) {
                    plan.native = Some(log.native.clone());
                    plan.instruction_hash.clone_from(&log.instruction_hash);
                    plan.stale = false;
                    boundary = i + 1;
                }
            } else if log.compacted && plan.native.is_some() {
                plan.native = None;
                plan.stale = true;
            }
        }
        if fresh {
            plan.native = None;
        }
        if plan.native.is_none() {
            boundary = 0;
        }
        for (name, log) in logs.into_iter().skip(boundary) {
            if !log.last_message.is_empty() || log.turns > 0 {
                plan.missed
                    .push((directory.join(name), log.harness.clone()));
                plan.turns += log.turns.max(1);
            }
        }
        Ok(plan)
    }

    pub fn create_log(
        &mut self,
        directory: &Path,
        config: &AgentConfig,
        native: &str,
        instruction_hash: Option<&str>,
    ) -> Result<SessionLog> {
        fs::create_dir_all(directory)?;
        let id = Uuid::now_v7();
        let path = directory.join(format!("{id}.jsonl"));
        let file = File::create_new(&path)
            .with_context(|| format!("could not create {}", path.display()))?;
        let first = self.lock.is_none();
        if first {
            file.try_lock()?;
        }
        let mut log = SessionLog {
            path,
            writer: BufWriter::new(file),
        };
        let segment = self.segment + 1;
        log.write(json!({
            "type":"session","id":id.to_string(),"conversation_id":self.id,
            "segment":segment,"acp_session_id":native,"harness":config.harness,
            "created_at":Utc::now(),"agent":config.name,"instruction_hash":instruction_hash
        }))?;
        if first {
            self.lock = Some(log.writer.get_ref().try_clone()?);
        }
        self.segment = segment;
        Ok(log)
    }
}

impl Continuation {
    /// Stream events rather than collecting potentially large tool outputs.
    pub fn visit(&self, mut visit: impl FnMut(&str, SessionEntry)) -> Result<()> {
        for (path, harness) in &self.missed {
            let mut records = Records::open(path)?;
            records.next_value()?;
            while let Some(value) = records.next_value()? {
                if let Some(event) = decode_entry(value)? {
                    visit(harness, event);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::CompactionEnd;
    use tempfile::tempdir;

    fn segment(root: &Path, c: &mut Conversation, harness: &str, text: &str) -> SessionLog {
        let config = AgentConfig::new("test", "test", "test", harness);
        let mut log = c.create_log(root, &config, "native", None).unwrap();
        log.begin_turn(None, false).unwrap();
        log.message(Role::User, text).unwrap();
        log
    }

    #[test]
    fn legacy_resume_uses_only_unambiguous_native_uuids() {
        let dir = tempdir().unwrap();
        let uuid = Uuid::now_v7().to_string();
        let id = format!("pi:{uuid}");
        for harness in ["pi", "codex"] {
            let header = json!({"acp_session_id":uuid,"harness":harness});
            fs::write(
                dir.path().join(format!("{harness}.jsonl")),
                format!("{header}\n"),
            )
            .unwrap();
            let c = Conversation::open(dir.path(), id.clone()).unwrap();
            assert_eq!(c.resume_id(), if harness == "pi" { &uuid } else { &id });
        }
    }

    #[test]
    fn index_rebuild_keeps_the_native_boundary_and_single_title() {
        let root = tempdir().unwrap();
        let root = root.path();
        let mut c = Conversation::new();
        segment(root, &mut c, "pi", "first").end_turn(true).unwrap();
        SessionLog::suggest_title(root, &c.id, "Project").unwrap();
        segment(root, &mut c, "codex", "second")
            .end_turn(true)
            .unwrap();
        assert!(Conversation::open(root, c.id.clone()).is_err());
        let id = c.id.clone();
        let _inherited_fd = c.lock.as_ref().unwrap().try_clone().unwrap();
        drop(c);
        fs::remove_file(root.join("index.json")).unwrap();
        let c = Conversation::open(root, id).unwrap();
        let plan = c.plan(root, "pi", false).unwrap();
        assert_eq!(plan.native.as_deref(), Some("native"));
        assert_eq!(plan.turns, 1);
        let sessions = SessionLog::list(root).unwrap();
        assert_eq!(sessions.len(), 1);
        assert!(sessions[0].matches("project pi codex"));
        assert_eq!(sessions[0].harness, "codex");
        assert_eq!(c.plan(root, "codex", false).unwrap().turns, 0);
        assert_eq!(c.plan(root, "claude", false).unwrap().turns, 2);
    }

    #[test]
    fn compaction_retires_old_bindings_and_ambiguous_turns_require_recovery() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let mut c = Conversation::new();
        segment(root, &mut c, "pi", "first").end_turn(true).unwrap();
        let mut log = segment(root, &mut c, "claude", "second");
        log.stream(&StreamEvent::Compaction(CompactionEnd::Completed))
            .unwrap();
        log.end_turn(true).unwrap();
        let plan = c.plan(root, "pi", false).unwrap();
        assert!(plan.stale && plan.native.is_none());
        assert_eq!(plan.turns, 2);
        assert_eq!(c.plan(root, "claude", false).unwrap().turns, 0);
        drop(segment(root, &mut c, "claude", "lost connection"));
        assert!(c.plan(root, "claude", false).unwrap().stale);
        segment(root, &mut c, "claude", "rejected")
            .end_turn(false)
            .unwrap();
        assert!(c.plan(root, "claude", false).unwrap().native.is_none());
        segment(root, &mut c, "claude", "accepted")
            .end_turn(true)
            .unwrap();
        assert_eq!(c.plan(root, "claude", false).unwrap().turns, 0);
    }

    #[test]
    fn legacy_id_collisions_are_separate_without_rewriting_logs() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        for harness in ["pi", "codex"] {
            let header = json!({"acp_session_id":"same","harness":harness});
            let message = json!({"type":"message","role":"user","content":harness});
            fs::write(
                root.join(format!("{harness}.jsonl")),
                format!("{header}\n{message}\n"),
            )
            .unwrap();
        }
        assert_eq!(SessionLog::list(root).unwrap().len(), 2);
        assert!(SessionLog::find(root, "same").is_err());
        let original = fs::read(root.join("pi.jsonl")).unwrap();
        let mut c = Conversation::open(root, "pi:same".into()).unwrap();
        assert_eq!(
            c.plan(root, "pi", false).unwrap().native.as_deref(),
            Some("same")
        );
        assert!(c.plan(root, "codex", false).unwrap().native.is_none());
        segment(root, &mut c, "codex", "continue")
            .end_turn(true)
            .unwrap();
        assert_eq!(SessionLog::list(root).unwrap().len(), 2);
        assert_eq!(fs::read(root.join("pi.jsonl")).unwrap(), original);
    }
}
