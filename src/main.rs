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
    let config = match Config::from(|name| std::env::var(name).ok()) {
        Ok(config) => config,
        Err(problem) => {
            eprintln!("stilebase-gate: {problem}");
            std::process::exit(2);
        }
    };
    // before any connection: the gate's ceiling, the open files its memory holds (limits.rs: set to it under a memory
    // limit, raised to it without one; STILEBASE_OPEN_FILES, the owner's, wins)
    let memory = config::own_memory();
    let limited = memory.limit.is_some();
    let ceiling = limits::set(
        limits::requests_for(memory, config.hold_budget_bytes),
        limited,
        config.open_files,
    );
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
        let listener = match tokio::net::TcpListener::bind(config.listen).await {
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
        if let Some(error) = &ceiling.error {
            tracing::warn!(open_files = ceiling.files, %error, "can't set the open-files limit");
        }
        if config.open_files.is_some() {
            tracing::info!(
                open_files = ceiling.files,
                requests = ceiling.requests,
                "requests at once, by STILEBASE_OPEN_FILES (past them, requests pass or go around)"
            );
            if limited && ceiling.requests > ceiling.wanted {
                tracing::warn!(
                    requests = ceiling.requests,
                    wanted = ceiling.wanted,
                    "STILEBASE_OPEN_FILES allows more requests at once than the memory limit holds: a flood can get the gate killed with every request in flight"
                );
            }
        } else if ceiling.requests < ceiling.wanted {
            tracing::warn!(
                open_files = ceiling.files,
                requests = ceiling.requests,
                wanted = ceiling.wanted,
                "the open-files limit holds fewer requests at once than the memory would: past them, requests go around the gate; raise the hard limit (LimitNOFILE under systemd, your container runtime's configuration)"
            );
        } else {
            tracing::info!(
                open_files = ceiling.files,
                requests = ceiling.requests.min(ceiling.wanted),
                "requests at once the memory holds (past them, requests pass or go around)"
            );
        }
        if let Some(soft) = ceiling.lowered {
            tracing::warn!(
                was = soft,
                open_files = ceiling.files,
                "the open-files limit set for the gate was lowered to what its memory holds (a flood past it would get the gate killed); for many WebSockets, set STILEBASE_OPEN_FILES"
            );
        }
        if config.open_files.is_none() && ceiling.wanted < limits::SMALL_REQUESTS {
            tracing::warn!(
                requests = ceiling.wanted,
                "the gate's memory holds few requests at once: give it 512 MiB or more (or a smaller STILEBASE_HOLD_BUDGET_BYTES)"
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
