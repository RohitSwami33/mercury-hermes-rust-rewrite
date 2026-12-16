//! The gateway executable and native clients bundle the stock plugins.

pub use mercury_gateway_core::{
    GatewayConfig, HostedRoomLease, METHODS, PeerIdentity, RunningGateway, SessionGrant,
    SessionOperation, SessionRoute, TlsConfig, client, messaging, replay, stock_plugins,
};
use std::{net::SocketAddr, path::Path, process::ExitCode};

pub use mercury_gateway_core::capture_report_environment;

pub struct Gateway;

const STOCK_MESSENGERS: &[messaging::StockAdapter] = &[
    mercury_discord_plugin::STOCK_ADAPTER,
    mercury_telegram_plugin::STOCK_ADAPTER,
    mercury_slack_plugin::STOCK_ADAPTER,
    mercury_whatsapp_plugin::LINKED_ADAPTER,
    mercury_whatsapp_plugin::CLOUD_ADAPTER,
];

fn configure_optional_plugins(config: &mut GatewayConfig) {
    #[cfg(feature = "a2a")]
    {
        config.peer_adapter = Some(mercury_a2a_plugin::load);
    }
    #[cfg(feature = "optimization")]
    {
        config.optimization_plugin = Some(mercury_gateway_core::OptimizationPlugin {
            refresh: mercury_optimization_plugin::refresh,
            prepare_summary: mercury_optimization_plugin::prepare_summary,
        });
    }
    #[cfg(not(any(feature = "optimization", feature = "a2a")))]
    let _ = config;
}

fn configure_stock_plugins(config: &mut GatewayConfig) {
    configure_optional_plugins(config);
    config.stock_adapters.extend_from_slice(STOCK_MESSENGERS);
    config.teams_plugin = Some(stock_plugins::TeamsPlugin {
        load: mercury_teams_plugin::load,
        initialize: mercury_teams_plugin::initialize,
    });
}

#[test]
fn stock_gateway_installs_the_optimization_policy_only_when_bundled() {
    let mut config = GatewayConfig::new("fixture", Default::default());
    assert!(config.optimization_plugin.is_none());
    configure_stock_plugins(&mut config);
    assert_eq!(config.optimization_plugin.is_some(), cfg!(feature = "optimization"));
}

impl Gateway {
    pub async fn start(mut config: GatewayConfig) -> anyhow::Result<RunningGateway> {
        configure_stock_plugins(&mut config);
        mercury_gateway_core::Gateway::start(config).await
    }
}

/// A shared listener with the bundled stock messaging adapters available to each profile.
pub struct GatewayHost(mercury_gateway_core::GatewayHost);

impl GatewayHost {
    pub async fn bind(bind: SocketAddr) -> anyhow::Result<Self> {
        Ok(Self(mercury_gateway_core::GatewayHost::bind(bind).await?))
    }

    pub fn address(&self) -> SocketAddr {
        self.0.address()
    }

    pub async fn start_profile(&self, mut config: GatewayConfig) -> anyhow::Result<owner::OwnerConnection> {
        configure_optional_plugins(&mut config);
        config.stock_adapters.extend_from_slice(STOCK_MESSENGERS);
        self.0.start_profile(config).await
    }

    pub async fn stop_profile(&self, home: &Path) -> anyhow::Result<bool> {
        self.0.stop_profile(home).await
    }

    pub async fn shutdown(self) -> anyhow::Result<()> {
        self.0.shutdown().await
    }
}

pub mod owner {
    pub use mercury_gateway_core::owner::{
        OwnerConnection, ScopedSessionTicket, discover, dispatch_role, ensure_configured,
        default_dir, ensure_local, profile_id,
    };

    pub async fn serve(args: impl IntoIterator<Item = String>) -> anyhow::Result<()> {
        mercury_gateway_core::owner::serve(args, super::configure_stock_plugins).await
    }

    /// Write an operator failure to stderr, leaving other errors to the launcher.
    pub fn report_operator_error(error: &anyhow::Error) -> bool {
        let Some(report) = mercury_gateway_core::owner::operator_error_json(error) else {
            return false;
        };
        eprintln!("{report}");
        true
    }
}

/// Run a packaged gateway, reporting operator failures as JSON on stderr.
pub fn run() -> anyhow::Result<ExitCode> {
    if let Some(code) = owner::dispatch_role() {
        std::process::exit(code);
    }
    let mut args = std::env::args().skip(1).peekable();
    if args.peek().is_some_and(|arg| arg == "gateway") {
        args.next();
    }
    match tokio::runtime::Runtime::new()?.block_on(owner::serve(args)) {
        Ok(()) => Ok(ExitCode::SUCCESS),
        Err(error) if owner::report_operator_error(&error) => Ok(ExitCode::FAILURE),
        Err(error) => Err(error),
    }
}
