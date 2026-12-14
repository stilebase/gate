//! stilebase-gate: Stilebase's gate as a reverse proxy in front of a whole site (spec/SPEC.md, section 12).

use stilebase_gate::config::{self, Config};
use stilebase_gate::{health, limits, proxy, VERSION};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version" | "version") => {
            println!("stilebase-gate {VERSION}");
            return;
        }
        // the container's own check (the image has no shell or curl)
        Some("health") => std::process::exit(health::cli(&args[1..])),
        _ => {}
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("STILEBASE_LOG")
                .unwrap_or_else(|_| "info".into()),
        )
        .init();
    let mut config = match Config::from(|name| std::env::var(name).ok()) {
        Ok(config) => config,
        Err(problem) => {
            eprintln!("stilebase-gate: {problem}");
            std::process::exit(2);
        }
    };
    // before any connection: the requests served at once, the connections kept, and the open files they need
    let wanted = config.max_requests.map_or_else(
        || limits::requests_for(config::own_memory(), config.hold_budget_bytes),
        |n| n as u64,
    );
    let prepared = limits::prepare(wanted);
    config.max_requests = Some(prepared.requests as usize);
    // without its health port the gate still serves the site (the checks it can't answer fail, never the site)
    let health_listener = config.health_listen.and_then(|address| {
        std::net::TcpListener::bind(address)
            .inspect_err(|error| {
                eprintln!(
                    "stilebase-gate: can't serve the health checks on {address}: {error}; serving the site without them"
                )
            })
            .ok()
    });
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    runtime.block_on(async move {
        let backlog = limits::backlog(limits::connections_for(prepared.requests));
        let listener = match limits::listen(config.listen, backlog) {
            Ok(listener) => listener,
            Err(error) => {
                eprintln!("stilebase-gate: can't listen on {}: {error}", config.listen);
                std::process::exit(2);
            }
        };
        tracing::info!(
            listen = %config.listen,
            health = %config.health_listen.map_or("off".to_string(), |a| a.to_string()),
            upstream = %config.upstream,
            "stilebase-gate {VERSION} serving"
        );
        if let Some(error) = &prepared.error {
            tracing::warn!(open_files = prepared.files, %error, "can't raise the open-files limit");
        }
        if prepared.requests < wanted {
            tracing::warn!(
                open_files = prepared.files,
                requests = prepared.requests,
                wanted,
                "the open-files limit holds fewer requests at once than the memory would: raise the hard limit (docker run --ulimit nofile=1048576, LimitNOFILE=1048576)"
            );
        } else {
            tracing::info!(
                open_files = prepared.files,
                requests = prepared.requests,
                connections = limits::connections_for(prepared.requests),
                "requests at once (more wait their turn); connections kept"
            );
        }
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("a SIGTERM handler");
        let shutdown = async move {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate.recv() => {}
            }
        };
        proxy::run_watched(listener, health_listener, config, shutdown).await;
    });
}
