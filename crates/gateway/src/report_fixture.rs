//! Shared CLIProxyAPI fixture for routing and messaging tests.
use futures_util::future::BoxFuture;
use mercury_engine::{Config, models::{ConfiguredEndpoint, Model as CatalogModel, ModelRoute, ProviderCatalog}};
use reqwest::Client;
use std::{path::Path, sync::atomic::{AtomicUsize, Ordering}};
use tokio::sync::Semaphore;

pub(crate) struct ReportFixture {
    pub(crate) calls: AtomicUsize,
    pub(crate) started: Semaphore,
    pub(crate) release: Semaphore,
}

impl ProviderCatalog for ReportFixture {
    fn cached(&self, _: &Config) -> Option<Vec<CatalogModel>> { None }
    fn discover<'a>(&self, _: &'a Config, _: &'a Client, _: bool) -> BoxFuture<'a, anyhow::Result<Vec<CatalogModel>>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn route<'a>(&self, _: &'a Config, _: &'a Client, _: Option<&'a str>) -> BoxFuture<'a, ModelRoute> {
        Box::pin(async { ModelRoute::default() })
    }
    fn context_length(&self, _: &Config) -> Option<u64> { None }
    fn identity(&self, config: &Config) -> Option<[u8; 32]> {
        (config.api_key == "proxy-fixture").then_some([7; 32])
    }
    fn group_label<'a>(&self, group: &'a str) -> &'a str { group }
    fn report<'a>(&self, _: &'a Config, _: &'a Client, _: Option<&'a str>, _: bool, _: bool)
        -> BoxFuture<'a, anyhow::Result<String>> {
        Box::pin(async { unreachable!("The gateway should dispatch the provider command") })
    }
    fn endpoints(&self, _: &Path) -> Vec<ConfiguredEndpoint> { Vec::new() }
    fn credential_variables(&self, _: &Path) -> Vec<String> { Vec::new() }
    fn command<'a>(&self, _: &'a Path, _: Config, args: &'a str) -> BoxFuture<'a, anyhow::Result<String>> {
        Box::pin(async move {
            assert_eq!(args, "quota lab devin");
            if REPORT.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                REPORT.started.add_permits(1);
                REPORT.release.acquire().await.unwrap().forget();
            }
            Ok("Devin · day 41% used · wk 10% used".into())
        })
    }
}

pub(crate) static REPORT: ReportFixture = ReportFixture {
    calls: AtomicUsize::new(0),
    started: Semaphore::const_new(0),
    release: Semaphore::const_new(0),
};
