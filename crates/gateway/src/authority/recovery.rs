//! Scan durable queues on a worker before admitting recovered work on the gateway runtime.
use super::*;

impl Shared {
    pub(crate) async fn recover_queued(self: &Arc<Self>) -> Result<()> {
        for (id, inspection) in inspect_queues(self.library.clone(), self.hosted_rooms).await? {
            let result = match inspection {
                Ok(false) => continue,
                Ok(true) => match self.session(&id).await {
                    Ok(session) => self.start_next(session),
                    Err(error) => Err(anyhow::anyhow!(error.message)),
                },
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                self.readiness.record_degradation(
                    "storage",
                    "session_recovery_failed",
                    "Review the saved sessions that could not be recovered.",
                );
                eprintln!("Skipped the queue of conversation {id}: {error:#}");
            }
        }
        Ok(())
    }
}

async fn inspect_queues(
    library: Library,
    hosted_rooms: bool,
) -> Result<Vec<(String, Result<bool>)>> {
    tokio::task::spawn_blocking(move || {
        Ok(library
            .authority_sessions()?
            .into_iter()
            .map(|summary| {
                let queued = needs_recovery(&summary.directory, hosted_rooms);
                (summary.id, queued)
            })
            .collect())
    })
    .await?
}

fn needs_recovery(directory: &Path, hosted_rooms: bool) -> Result<bool> {
    let settings = Settings::read(directory)?;
    if settings.channel_route.is_some() || settings.is_telegram_session() {
        return Ok(false);
    }
    let (_, authority) = mercury_engine::read_conversation(directory)?;
    let Some(authority) = authority
        .map(serde_json::from_value::<Authority>)
        .transpose()?
    else {
        return Ok(false);
    };
    let Some(head) = authority
        .receipts
        .iter()
        .find(|receipt| receipt.status != "terminal")
    else {
        return Ok(false);
    };
    if authority
        .route
        .check_hosted_execution(hosted_rooms)
        .is_err()
    {
        return Ok(true);
    }
    if head.status != "queued" {
        return Ok(false);
    }
    ensure!(
        authority.route.matches_receipt(head),
        "Queued admission belongs to an obsolete session route"
    );
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn catalog_contention_during_recovery_yields_the_gateway_thread() {
        let root = tempfile::tempdir().unwrap();
        let library = Library::open(root.path()).unwrap();
        let lock = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.path().join("library.lock"))
            .unwrap();
        fs2::FileExt::lock_exclusive(&lock).unwrap();
        let (release, wait) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let yielded = wait.recv_timeout(std::time::Duration::from_secs(5)).is_ok();
            drop(lock);
            yielded
        });
        let (rows, _) = tokio::join!(biased; inspect_queues(library, false), async { let _ = release.send(()); });
        assert!(
            holder.join().unwrap(),
            "the scan blocked the only runtime thread"
        );
        assert!(rows.unwrap().is_empty());
    }
}
