use super::{tests::call, *};
use tokio::sync::mpsc::error::TryRecvError;

async fn wait(registry: &mut Registry, id: &str) -> Result<Value> {
    call(
        registry,
        "process_manage",
        json!({"action":"wait", "session_id":id, "timeout":1}),
    )
    .await
}

#[tokio::test]
async fn a_process_that_exited_before_wait_returns_its_receipt_without_a_callback() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut owner = Registry::new(root.path(), root.path());
    let mut rx = owner.controls().subscribe_to_completions(1)?;
    let launched = call(
        &mut owner,
        "terminal",
        json!({"background":true,"command":"printf finished; exit 7"}),
    )
    .await?;
    let id = launched["session_id"].as_str().unwrap();
    let mut observed = owner.jobs[0].done.clone();
    drop(timeout(Duration::from_secs(15), observed.wait_for(Option::is_some)).await??);
    let first = wait(&mut owner, id).await?;
    assert_eq!(first["status"], "exited");
    assert_eq!(first["exit_code"], 7);
    assert_eq!(first["output"], "finished");
    assert_eq!(first["timed_out"], false);
    assert!(first.get("completion_reserved").is_none());
    let again = wait(&mut owner, id).await?;
    assert_eq!(again["output"], "");
    assert_eq!(again["timed_out"], false);
    assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));

    let mut restart = Registry::new(root.path(), root.path());
    let saved = wait(&mut restart, id).await?;
    assert_eq!(saved["exit_code"], 7);
    assert_eq!(saved["timed_out"], false);
    assert!(saved.get("completion_reserved").is_none());
    Ok(())
}

#[tokio::test]
async fn retrying_two_timeouts_only_reserves_one_event_for_the_owner() -> Result<()> {
    let root = tempfile::tempdir()?;
    let other = tempfile::tempdir()?;
    let mut owner = Registry::new(root.path(), root.path());
    let mut foreign = Registry::new(root.path(), other.path());
    let controls = owner.controls();
    let mut rx = controls.subscribe_to_completions(2)?;
    let mut foreign_rx = foreign.controls().subscribe_to_completions(2)?;
    let launched = call(
        &mut owner,
        "terminal",
        json!({
            "background":true, "command":"read -r line; printf '%s' \"$line\"; exit 3"
        }),
    )
    .await?;
    let id = launched["session_id"].as_str().unwrap();
    assert!(wait(&mut foreign, id).await.is_err());
    for _ in 0..3 {
        let reply = wait(&mut owner, id).await?;
        assert_eq!(reply["status"], "running");
        assert_eq!(reply["timed_out"], true);
        assert_eq!(reply["completion_reserved"], true);
        assert_eq!(rx.capacity(), 1);
        assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));
    }
    call(
        &mut owner,
        "process_manage",
        json!({"action":"submit", "session_id":id, "data":"done"}),
    )
    .await?;
    let event = timeout(Duration::from_secs(15), rx.recv()).await?.unwrap();
    assert_eq!(
        event,
        ProcessCompletion {
            process_id: id.into(),
            exit_code: Some(3),
            failed_to_observe: false
        }
    );
    let completed = wait(&mut owner, id).await?;
    assert_eq!(completed["timed_out"], false);
    assert_eq!(completed["output"], "done");
    assert!(completed.get("completion_reserved").is_none());
    assert_eq!(rx.capacity(), 2);
    assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));
    assert_eq!(foreign_rx.try_recv(), Err(TryRecvError::Empty));
    assert!(wait(&mut foreign, id).await.is_err());
    Ok(())
}

fn controlled(id: &str) -> (Job, watch::Sender<Option<Exit>>) {
    let (tx, done) = watch::channel(None);
    let job = Job {
        id: id.into(),
        pid: None,
        stdin: None,
        pty: None,
        stop: CancellationToken::new(),
        done,
        log: Default::default(),
        cursor: 0,
        turn: 0,
        persist_on_release: false,
        unread: Default::default(),
    };
    (job, tx)
}

#[tokio::test]
async fn unsupported_or_full_delivery_reports_what_wait_observed() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut registry = Registry::new(root.path(), root.path());
    let controls = registry.controls();
    let (first, first_tx) = controlled("proc_first");
    let (second, second_tx) = controlled("proc_second");
    controls.register(&first, root.path(), "one");
    controls.register(&second, root.path(), "two");
    registry.jobs.extend([first, second]);
    let no_listener = wait(&mut registry, "proc_first").await?;
    assert_eq!(no_listener["status"], "running");
    assert_eq!(no_listener["timed_out"], true);
    assert!(no_listener.get("completion_reserved").is_none());
    let mut rx = controls.subscribe_to_completions(1)?;
    assert!(controls.subscribe_to_completions(1).is_err());
    assert!(controls.reserve_completion(&registry.jobs[0]));
    assert_eq!(rx.capacity(), 0);
    let full = wait(&mut registry, "proc_second").await?;
    assert_eq!(full["status"], "running");
    assert_eq!(full["timed_out"], true);
    assert!(full.get("completion_reserved").is_none());
    first_tx.send_replace(Some(Exit {
        code: Some(1),
        error: None,
    }));
    let event = timeout(Duration::from_secs(2), rx.recv()).await?.unwrap();
    assert_eq!(event.process_id, "proc_first");
    assert_eq!(event.exit_code, Some(1));
    assert!(!event.failed_to_observe);
    second_tx.send_replace(Some(Exit {
        code: Some(0),
        error: None,
    }));
    let finished = wait(&mut registry, "proc_second").await?;
    assert_eq!(finished["status"], "exited");
    assert_eq!(finished["timed_out"], false);
    assert!(finished.get("completion_reserved").is_none());
    assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));
    Ok(())
}

#[tokio::test]
async fn a_replaced_receiver_does_not_inherit_or_steal_notifications() -> Result<()> {
    let controls = ProcessControls::default();
    let (job, tx) = controlled("proc_one");
    assert!(controls.subscribe_to_completions(0).is_err());
    assert!(controls.subscribe_to_completions(MAX_JOBS + 1).is_err());
    let old = controls.subscribe_to_completions(MAX_JOBS)?;
    assert!(!controls.reserve_completion(&job));
    controls.register(&job, Path::new("."), "first");
    assert!(controls.reserve_completion(&job));
    controls.register(&job, Path::new("."), "first");
    assert!(controls.reserve_completion(&job));
    assert_eq!(old.capacity(), MAX_JOBS - 1);
    drop(old);
    assert!(!controls.reserve_completion(&job));
    let mut new = controls.subscribe_to_completions(1)?;
    assert_eq!(new.capacity(), 1);
    assert!(controls.reserve_completion(&job));
    assert_eq!(new.capacity(), 0);
    tx.send_replace(Some(Exit {
        code: None,
        error: Some("private detail".into()),
    }));
    let event = timeout(Duration::from_secs(2), new.recv()).await?.unwrap();
    assert_eq!(event.process_id, "proc_one");
    assert!(event.failed_to_observe);
    assert_eq!(event.exit_code, None);
    assert!(!format!("{event:?}").contains("private detail"));
    assert_eq!(new.try_recv(), Err(TryRecvError::Empty));
    Ok(())
}

#[tokio::test]
async fn a_finished_watch_is_retained_between_timeout_and_reservation() -> Result<()> {
    let controls = ProcessControls::default();
    let mut rx = controls.subscribe_to_completions(1)?;
    let (mut job, tx) = controlled("proc_quick");
    controls.register(&job, Path::new("."), "example");
    tx.send_replace(Some(Exit {
        code: Some(5),
        error: None,
    }));
    drop(tx);
    assert!(controls.reserve_completion(&job));
    let event = timeout(Duration::from_secs(2), rx.recv()).await?.unwrap();
    assert_eq!(event.exit_code, Some(5));
    let late = job.poll_page(OutputLimits::from(&ProfileSettings::default()), Some(true));
    assert_eq!(late["status"], "exited");
    assert_eq!(late["timed_out"], false);
    assert_eq!(late["exit_code"], 5);
    let (lost, writer) = controlled("proc_lost");
    controls.register(&lost, Path::new("."), "lost");
    assert!(controls.reserve_completion(&lost));
    drop(writer);
    let lost = timeout(Duration::from_secs(2), rx.recv()).await?.unwrap();
    assert_eq!(lost.process_id, "proc_lost");
    assert!(lost.failed_to_observe);
    assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));
    Ok(())
}
