use crate::{
    app::App,
    auth::{ApiKeys, require_auth},
    counter::{ClickCounter, start_counter_flusher},
    db::PostgresDb,
    db_pool::DbPool,
    handler::{
        handle_create, handle_health, handle_public_create, handle_redirect, handle_x402_create,
    },
    migrations::run_migrations,
};
use axum::{
    Router, middleware,
    routing::{get, post},
};
use axum_turnstile::TurnstileLayer;
use clap::Parser;
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::net::TcpListener;
use tower_http::{cors::CorsLayer, trace::TraceLayer};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};
use x402_axum::{PriceTag, X402Middleware, facilitator_client::FacilitatorClient};
use x402_rs::network::{Network, USDCDeployment};

/// Must exceed the facilitator's own receipt timeout (x402-rs default: 30s) plus its checks,
/// or a payer can be charged without getting a link.
const X402_FACILITATOR_TIMEOUT: Duration = Duration::from_secs(90);

/// The `endpoint` label given to a request that matched no route.
///
/// The metrics registry never drops a series, so labelling 404s with the path
/// they asked for lets anyone mint unbounded cardinality by guessing URLs — a
/// routine credential scanner adds a thousand in a minute, and every scrape
/// pays to serialise them from then on.
const UNMATCHED_ENDPOINT: &str = "unmatched";

/// The metrics layer and the handle `/metrics` renders from.
///
/// A function rather than an inline `pair()` because the test that checks what
/// this labels has to build the same thing the server runs.
fn metrics_pair() -> (
    axum_prometheus::PrometheusMetricLayer<'static>,
    axum_prometheus::metrics_exporter_prometheus::PrometheusHandle,
) {
    axum_prometheus::PrometheusMetricLayerBuilder::new()
        .with_endpoint_label_type(axum_prometheus::EndpointLabel::MatchedPathWithFallbackFn(
            |_| UNMATCHED_ENDPOINT.to_owned(),
        ))
        .with_default_metrics()
        .build_pair()
}

mod app;
mod auth;
mod counter;
mod db;
mod db_pool;
mod handler;
mod migrations;
mod models;
mod schema;
mod signals;

pub const GIT_HASH: &str = env!("VERGEN_GIT_SHA");

#[cfg(not(debug_assertions))]
#[must_use]
pub const fn is_debug() -> bool {
    false
}

#[cfg(debug_assertions)]
#[must_use]
pub const fn is_debug() -> bool {
    true
}

#[derive(Default, Parser, Debug)]
struct Arguments {
    #[arg(long, default_value_t = true, help = "Relax CORS", env = "RELAX_CORS")]
    cors_relaxed: bool,

    #[arg(long, default_value_t = 8080, help = "Port to listen on", env = "PORT")]
    port: u16,

    #[arg(long, default_value_t = 100, help = "Cache size", env = "CACHE_SIZE")]
    cache_size: usize,

    #[arg(long, default_value_t = 6, help = "Hash length", env = "HASH_LENGTH")]
    hash_length: usize,

    #[arg(
        long,
        default_value_t = 3,
        help = "Stats DB Flush Interval",
        env = "STATS_FLUSH_INTERVAL_SECS"
    )]
    stats_flush_interval_secs: u64,

    #[arg(long, help = "Logging level of the Rust log", env = "RUST_LOG")]
    #[clap(default_value_t = String::from("info,tower_http=debug"))]
    rust_log_level: String,

    #[arg(long, env = "DATABASE_URL")]
    db_url: String,

    #[arg(
        long,
        default_value_t = 10,
        help = "DB pool size",
        env = "DB_POOL_SIZE"
    )]
    db_pool_size: usize,

    #[arg(long, default_value_t = String::from("http://localhost:8080"), env = "URL_PREFIX")]
    url_prefix: String,

    #[arg(long, default_value_t = String::new(), env = "KEYS")]
    keys: String,

    #[arg(long, default_value_t = String::from("1x0000000000000000000000000000000AA"), env = "TURNSTILE_SECRET")]
    turnstile_secret: String,

    #[arg(long, default_value_t = String::from("http://localhost:8081"), env = "X402_FACILITATOR_URL")]
    x402_facilitator_url: String,

    #[arg(long, default_value_t = String::from("0.01"), env = "X402_PRICE_PER_LINK")]
    x402_price_per_link: String,

    #[arg(long, env = "X402_MERCHANT_WALLET")]
    x402_merchant_wallet: Option<String>,
}

fn setup_cors(relaxed: bool) -> CorsLayer {
    if relaxed {
        tracing::info!("cors setup: very_permissive");
        CorsLayer::very_permissive().allow_credentials(true)
    } else {
        tracing::info!("cors setup: default");
        CorsLayer::new()
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Arguments::parse();

    let log_level = args.rust_log_level;

    let cors_relaxed = args.cors_relaxed;

    tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::new(log_level.clone()))
        .with(tracing_subscriber::fmt::layer().with_ansi(is_debug()))
        .init();

    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .expect("Could not install rustls default crypto provider.");

    tracing::info!(git = %GIT_HASH, log = log_level, cors_relaxed, cache_size = args.cache_size, "server starting");

    run_migrations(&args.db_url)?;

    let dbpool = DbPool::build(&args.db_url, args.db_pool_size).await?;

    let counter = Arc::new(ClickCounter::new());

    tokio::spawn(start_counter_flusher(
        Arc::clone(&counter),
        dbpool.clone(),
        Duration::from_secs(args.stats_flush_interval_secs),
    ));

    let api_keys = ApiKeys::new(&args.keys);

    let app = App::new(
        args.url_prefix,
        args.hash_length,
        Arc::new(PostgresDb::new(dbpool)),
        Arc::clone(&counter),
        args.cache_size,
    );

    let pub_api = Router::new()
        .route("/shorten", post(handle_public_create))
        .layer(TurnstileLayer::from_secret(args.turnstile_secret));

    // x402 payment endpoint (optional - only if merchant wallet is configured)
    let x402_router = if let Some(merchant_wallet) = args.x402_merchant_wallet {
        tracing::info!(
            facilitator = %args.x402_facilitator_url,
            price = %args.x402_price_per_link,
            merchant = %merchant_wallet,
            "x402 payment endpoint enabled"
        );

        let facilitator = FacilitatorClient::try_from(args.x402_facilitator_url.as_str())
            .expect("Failed to create x402 facilitator client")
            .with_timeout(X402_FACILITATOR_TIMEOUT);
        let x402 = X402Middleware::new(facilitator);

        // Parse merchant wallet address
        let merchant_address: x402_rs::types::EvmAddress = merchant_wallet
            .parse()
            .expect("Invalid merchant wallet address");

        // Parse price as float, then convert to token units (USDC has 6 decimals)
        let price_usdc: f64 = args
            .x402_price_per_link
            .parse()
            .expect("Invalid price format");

        // Convert to base units (multiply by 10^6 for USDC)
        let price_base_units = (price_usdc * 1_000_000.0) as u64;

        // Create price tags for both Base mainnet and Base Sepolia
        let usdc_base = USDCDeployment::by_network(Network::Base);
        let price_tag_base = PriceTag::new(merchant_address, price_base_units, usdc_base);

        let usdc_sepolia = USDCDeployment::by_network(Network::BaseSepolia);
        let price_tag_sepolia = PriceTag::new(merchant_address, price_base_units, usdc_sepolia);

        tracing::info!(
            merchant = ?merchant_address,
            amount = price_base_units,
            networks = "base-mainnet, base-sepolia",
            "x402 price tags configured"
        );

        Router::new()
            .route("/x402/shorten", post(handle_x402_create))
            .layer(
                x402.with_description("Link shortening service")
                    .settle_before_execution()
                    .with_price_tag(price_tag_base) // Base mainnet (first one)
                    .or_price_tag(price_tag_sepolia), // Base Sepolia testnet (add to list)
            )
    } else {
        tracing::info!("x402 payment endpoint disabled (no merchant wallet configured)");
        Router::new()
    };

    let (prometheus_layer, metrics_handler) = metrics_pair();

    let router = Router::new()
        //authenticated routes
        .route("/link/create", post(handle_create))
        .route_layer(middleware::from_fn_with_state(api_keys, require_auth))
        //public routes
        .route("/{id}", get(handle_redirect))
        .merge(pub_api)
        .merge(x402_router)
        .route("/health", get(handle_health))
        .route("/metrics", get(async move || metrics_handler.render()))
        .layer(TraceLayer::new_for_http())
        .layer(setup_cors(cors_relaxed))
        .layer(prometheus_layer)
        .with_state(Arc::clone(&app));

    let addr = SocketAddr::from(([0, 0, 0, 0], args.port));

    tracing::info!("listening on https://{}", addr);
    tracing::info!("listening on http://{}", addr);

    let (tx, rx) = tokio::sync::oneshot::channel::<()>();

    signals::create_term_signal_handler(tx);

    let listener = TcpListener::bind(addr).await?;

    let server = axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    );

    let graceful = server.with_graceful_shutdown(async {
        rx.await.ok();
    });

    if let Err(e) = graceful.await {
        tracing::error!("server error: {}", e);
    }

    Ok(())
}

#[cfg(test)]
mod metrics_test {
    use super::{UNMATCHED_ENDPOINT, metrics_pair};
    use axum::{Router, body::Body, http::Request, routing::get};
    use tower::ServiceExt;

    /// A path that matched no route must not reach the `endpoint` label.
    ///
    /// The registry never drops a series, so the alternative is any stranger
    /// minting unbounded cardinality by guessing URLs — which is what a
    /// credential scanner does by the thousand, and what every later scrape
    /// then pays to serialise. `/{id}` swallows the single-segment guesses;
    /// what got through here were the deeper ones.
    #[tokio::test]
    async fn unmatched_paths_share_one_label() {
        let (layer, handle) = metrics_pair();

        let app = Router::new()
            .route("/health", get(|| async { "ok" }))
            .route("/{id}", get(|| async { "ok" }))
            .layer(layer);

        for path in [
            "/health",
            "/abc123",
            "/wordpress/wp-includes/wlwmanifest.xml",
            "/app/config/mailgun/settings.php",
        ] {
            app.clone()
                .oneshot(
                    Request::builder()
                        .uri(path)
                        .body(Body::empty())
                        .expect("request should be well formed"),
                )
                .await
                .expect("router is infallible");
        }

        let rendered = handle.render();

        for probed in ["wlwmanifest", "mailgun"] {
            assert!(
                !rendered.contains(probed),
                "a probed path reached a label:\n{rendered}",
            );
        }
        assert!(
            rendered.contains(&format!("endpoint=\"{UNMATCHED_ENDPOINT}\"")),
            "unmatched requests were not folded together:\n{rendered}",
        );

        // The routes that do exist keep reporting themselves, and the id is a
        // pattern rather than whatever was asked for.
        assert!(
            rendered.contains("endpoint=\"/health\""),
            "a real route lost its label:\n{rendered}",
        );
        assert!(
            rendered.contains("endpoint=\"/{id}\"") && !rendered.contains("abc123"),
            "a path parameter leaked into a label:\n{rendered}",
        );
    }
}
