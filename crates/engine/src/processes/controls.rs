//! Read and stop background jobs without waiting for the turn holding the model session.
use super::{Exit, Job, Log, MAX_JOBS};
use crate::herdr::{Core, Terminal};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
struct Running {
    id: String,
    pid: Option<u32>,
    cwd: PathBuf,
    command: String,
    log: Arc<Mutex<Log>>,
    stop: CancellationToken,
    done: watch::Receiver<Option<Exit>>,
    pty: Option<(Core, Terminal)>,
    turn: usize,
    persist_on_release: bool,
    started: std::time::Instant,
    completion: Option<mpsc::WeakSender<ProcessCompletion>>,
}

impl Running {
    fn row(&self) -> Value {
        let exit = self.done.borrow().clone();
        let (captured, _) = self.log.lock().expect("process log").snapshot(0, exit.is_none());
        let mut text = captured["output"].as_str().unwrap_or("").to_owned();
        crate::privacy::redact(&mut text);
        let start = text.char_indices().rev().nth(1999).map_or(0, |(i, _)| i);
        let mut cmd = self.command.clone();
        crate::privacy::redact(&mut cmd);
        json!({"session_id":self.id,"command":cmd,"cwd":self.cwd,"pid":self.pid,
            "status":if exit.is_some() {"exited"} else {"running"},"exit_code":exit.as_ref().and_then(|e|e.code),
            "output_tail":&text[start..],"session_scoped":true,"persist_on_release":self.persist_on_release,
            "uptime":exit.is_none().then(|| self.started.elapsed().as_secs())})
    }
}

#[derive(Clone, Default)]
pub struct ProcessControls {
    entries: Arc<Mutex<VecDeque<Running>>>,
    completions: Arc<Mutex<Option<mpsc::Sender<ProcessCompletion>>>>,
    pub(super) owner: Option<(Core, String)>,
}

impl ProcessControls {
    pub(super) fn register(&self, job: &Job, cwd: &Path, command: &str) {
        let mut entries = self.entries.lock().expect("process controls");
        // A retried PTY launch can register the same job again.
        let completion = entries.iter().find(|p| p.id == job.id).and_then(|p| p.completion.clone());
        entries.retain(|p| p.id != job.id);
        if entries.len() >= MAX_JOBS
            && let Some(i) = entries.iter().position(|p| p.done.borrow().is_some())
        {
            entries.remove(i);
        }
        entries.push_back(Running {
            id: job.id.clone(),
            pid: job.pid,
            cwd: cwd.into(),
            command: command.into(),
            log: job.log.clone(),
            stop: job.stop.clone(),
            done: job.done.clone(),
            pty: job.pty.clone(),
            turn: job.turn,
            persist_on_release: job.persist_on_release,
            started: std::time::Instant::now(),
            completion,
        });
    }

    pub fn has_running_jobs(&self) -> bool {
        self.entries
            .lock()
            .expect("process controls")
            .iter()
            .any(|p| p.done.borrow().is_none())
    }

    pub async fn list(&self) -> Result<Vec<Value>> {
        let mut rows: Vec<_> = self
            .entries
            .lock()
            .expect("process controls")
            .iter()
            .map(Running::row)
            .collect();
        if let Some((core, owner)) = &self.owner {
            for t in core.agent_terminals(owner)? {
                if rows.iter().any(|r| r["session_id"] == t.id) {
                    continue;
                }
                let status = core.status(&t).await?;
                rows.push(
                    json!({"session_id":t.id,"command":t.shell,"cwd":t.cwd,"pid":status["pid"],
                    "status":if status["state"] == "live" {"running"} else {"exited"},
                    "exit_code":status["exit_code"],"session_scoped":true}),
                );
            }
        }
        Ok(rows)
    }

    pub async fn kill(&self, id: &str) -> Result<Option<Value>> {
        let entry = self
            .entries
            .lock()
            .expect("process controls")
            .iter()
            .find(|p| p.id == id)
            .cloned();
        if let Some(mut p) = entry {
            let already = p.done.borrow().is_some();
            if !already {
                if let Some((core, t)) = &p.pty {
                    core.kill(t).await?;
                } else {
                    p.stop.cancel();
                }
                tokio::time::timeout(Duration::from_secs(10), p.done.wait_for(Option::is_some))
                    .await
                    .context("Process termination pending")??;
            }
            let mut row = p.row();
            row["status"] = json!(if already { "already_exited" } else { "killed" });
            row["output"] = row["output_tail"].clone();
            return Ok(Some(row));
        }
        if let Some((core, owner)) = &self.owner
            && let Some(t) = core.lookup(id)?
            && t.conversation_id.as_deref() == Some(owner.as_str())
        {
            let status = core.status(&t).await?;
            let already = status["state"] == "finished";
            core.kill(&t).await?;
            return Ok(Some(
                json!({"session_id":id,"status":if already {"already_exited"} else {"killed"},"exit_code":status["exit_code"]}),
            ));
        }
        Ok(None)
    }

    fn owned_by_turn(&self, turn: usize) -> Result<Vec<String>> {
        let entries = self.entries.lock().expect("process controls");
        let mut ids: Vec<_> = entries.iter()
            .filter(|entry| entry.turn == turn && !entry.persist_on_release && entry.done.borrow().is_none())
            .map(|entry| entry.id.clone()).collect();
        if let Some((core, owner)) = &self.owner {
            // Core commits the owner before launching the command. An attach failure can leave
            // only this durable binding, even after the gateway has restarted.
            ids.extend(core.agent_terminals(owner)?.into_iter()
                .filter(|terminal| terminal.release_turn == Some(turn) && !entries.iter().any(|entry| entry.id == terminal.id))
                .map(|terminal| terminal.id));
        }
        Ok(ids)
    }

    /// An abandoned turn releases only the jobs it started. Explicitly
    /// persisted jobs survive; an explicit kill or stop still reaches them.
    pub async fn release_turn(&self, turn: usize) -> Result<usize> {
        let ids = self.owned_by_turn(turn)?;
        let mut released = 0;
        for id in ids {
            if self.kill(&id).await?.is_some_and(|result| result["status"] == "killed") { released += 1; }
        }
        Ok(released)
    }

    pub async fn stop(&self) -> Result<usize> {
        let mut killed = 0;
        for row in self.list().await? {
            if row["status"] == "running"
                && let Some(id) = row["session_id"].as_str()
                && let Some(outcome) = self.kill(id).await?
                && outcome["status"] == "killed"
            {
                killed += 1;
            }
        }
        Ok(killed)
    }
}

/// Status only. Output and the original command stay in the owning session.
#[derive(Debug, PartialEq, Eq)]
pub struct ProcessCompletion {
    pub process_id: String,
    pub exit_code: Option<i32>,
    pub failed_to_observe: bool,
}

impl ProcessControls {
    /// Install one bounded, in-process receiver for this conversation. A
    /// dropped receiver may be replaced. Its pending events cannot migrate.
    pub fn subscribe_to_completions(
        &self,
        capacity: usize,
    ) -> Result<mpsc::Receiver<ProcessCompletion>> {
        ensure!(
            (1..=MAX_JOBS).contains(&capacity),
            "Invalid process completion capacity"
        );
        let mut active = self.completions.lock().expect("process completions");
        ensure!(
            active.as_ref().is_none_or(mpsc::Sender::is_closed),
            "This conversation already has a completion receiver"
        );
        let (tx, rx) = mpsc::channel(capacity);
        *active = Some(tx);
        Ok(rx)
    }

    // Reserve before promising a notification. Waiting on the retained watch
    // value also sees an exit published between the timeout and subscription.
    pub(super) fn reserve_completion(&self, job: &Job) -> bool {
        let Some(sender) = self
            .completions
            .lock()
            .expect("process completions")
            .clone()
        else {
            return false;
        };
        let mut entries = self.entries.lock().expect("process controls");
        let Some(entry) = entries.iter_mut().find(|entry| entry.id == job.id) else {
            return false;
        };
        if sender.is_closed() {
            return false;
        }
        if let Some(previous) = entry
            .completion
            .as_ref()
            .and_then(mpsc::WeakSender::upgrade)
            && previous.same_channel(&sender)
        {
            return true;
        }
        let Ok(permit) = sender.clone().try_reserve_owned() else {
            return false;
        };
        entry.completion = Some(sender.downgrade());
        let mut done = job.done.clone();
        let process_id = job.id.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = sender.closed() => {}
                result = done.wait_for(Option::is_some) => {
                    let observed = result.ok().and_then(|exit| exit.clone());
                    permit.send(ProcessCompletion {
                        process_id,
                        exit_code: observed.as_ref().and_then(|exit| exit.code),
                        failed_to_observe: observed.is_none_or(|exit| exit.error.is_some()),
                    });
                }
            }
        });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn process_list_reports_elapsed_seconds_for_a_live_job() {
        let (finished, done) = watch::channel(None);
        let controls = ProcessControls::default();
        let job = Job {
            id: "fixture".into(), pid: None, stdin: None, pty: None,
            stop: CancellationToken::new(), done, log: Default::default(), cursor: 0,
            turn: 0, persist_on_release: false, unread: Default::default(),
        };
        controls.register(&job, Path::new("."), "test process");
        controls.entries.lock().unwrap()[0].started -= Duration::from_secs(3);
        assert!(controls.list().await.unwrap()[0]["uptime"].as_u64().unwrap() >= 3);
        finished.send(Some(Exit { code: Some(0), error: None })).unwrap();
        assert!(controls.list().await.unwrap()[0]["uptime"].is_null());
    }

    #[test]
    fn release_recovers_turn_ownership_without_an_attached_reader() {
        let profile = tempfile::tempdir().unwrap();
        let core = Core::new(profile.path()).unwrap();
        let active = core.shell_launch_id("active");
        let persistent = core.shell_launch_id("persistent");
        let foreign = core.shell_launch_id("foreign");
        for (id, owner, turn) in [(&active,"chat",Some(7)), (&persistent,"chat",None), (&foreign,"elsewhere",Some(7))] {
            let record = json!({"id":id,"cwd":profile.path(),"shell":"sh","name":"fixture","conversation_id":owner,
                "tool_call_id":"7:call","release_turn":turn});
            std::fs::write(profile.path().join("terminal-host").join(format!("{id}.json")), record.to_string()).unwrap();
        }
        let controls = ProcessControls {owner:Some((core, "chat".into())), ..Default::default()};
        assert_eq!(controls.owned_by_turn(7).unwrap(), [active]);
        assert!(controls.owned_by_turn(8).unwrap().is_empty());
    }
}
