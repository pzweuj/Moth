use std::net::SocketAddr;

use moth_server::{config::Config, db, router, state::AppState};
use tracing::info;

#[tokio::main]
async fn main() -> Result<(), moth_server::error::AppError> {
    let config = Config::from_env()?;
    config.init_tracing()?;

    let pools = db::connect_pools(&config).await?;
    let bind_addr: SocketAddr = config.bind_addr;
    let state = AppState::with_pools(config.clone(), pools);
    let app = router(state.clone());
    let listener = tokio::net::TcpListener::bind(bind_addr).await?;

    // Purge expired sessions hourly; expired tokens are otherwise only
    // removed when the exact token is replayed.
    let purge_state = state.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(60 * 60));
        loop {
            interval.tick().await;
            match moth_server::auth::purge_expired_sessions(&purge_state).await {
                Ok(count) if count > 0 => tracing::info!(count, "purged expired sessions"),
                Ok(_) => {}
                Err(error) => tracing::warn!(%error, "could not purge expired sessions"),
            }
        }
    });

    // Index the library in the background on startup; the scan task is
    // short-lived and never blocks the server.
    let scan_state = state.clone();
    tokio::spawn(async move {
        if let Err(error) = moth_server::library::start_initial_scan(&scan_state).await {
            tracing::warn!(%error, "could not start initial library scan");
        }
    });

    info!(address = %bind_addr, "Moth server listening");
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await
    .map_err(Into::into)
}

#[cfg(unix)]
async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};

    let ctrl_c = async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            tracing::error!(%error, "failed to install Ctrl+C handler");
        }
    };

    let terminate = async {
        match signal(SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(error) => {
                tracing::error!(%error, "failed to install SIGTERM handler");
            }
        }
    };

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    tracing::info!("shutdown signal received");
}

#[cfg(not(unix))]
async fn shutdown_signal() {
    if let Err(error) = tokio::signal::ctrl_c().await {
        tracing::error!(%error, "failed to install Ctrl+C handler");
    }
    tracing::info!("shutdown signal received");
}
