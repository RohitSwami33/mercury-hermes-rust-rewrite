use mercury_gateway::owner::{self, OwnerConnection};
use std::{future::Future, path::Path, time::Duration};
use tokio::time::{error::Elapsed, sleep, timeout};

pub async fn wait_for_owner(root: &Path, startup_timeout: Duration) -> OwnerConnection {
    wait_for_discovery(startup_timeout, || owner::discover(root))
        .await
        .unwrap_or_else(|error| panic!("gateway discovery failed: {error:#}"))
}

pub async fn wait_for_discovery<T, F, Fut>(
    startup_timeout: Duration,
    mut probe: F,
) -> anyhow::Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = anyhow::Result<Option<T>>>,
{
    let mut last_timeout = None;
    let owner = timeout(startup_timeout, async {
        loop {
            match probe().await {
                Ok(Some(owner)) => return Ok(owner),
                Ok(None) => {}
                Err(error) if error.is::<Elapsed>() => last_timeout = Some(error),
                Err(error) => return Err(error),
            }
            sleep(Duration::from_millis(40)).await;
        }
    })
    .await;

    match owner {
        Ok(result) => result,
        Err(error) => Err(anyhow::Error::new(error).context(format!(
            "gateway did not publish a profile endpoint (last probe timeout: {last_timeout:?})"
        ))),
    }
}
