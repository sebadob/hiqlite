use crate::server::args::LogLevel;
use tracing_subscriber::filter::EnvFilter;

pub fn init_logging(level: &LogLevel, _node_id: Option<u64>) {
    // The level a node is started with is the default directive, and `RUST_LOG` replaces it
    // completely when it is set. That is the way out of the openraft pin of `LogLevel`.
    let filter = EnvFilter::builder()
        .with_default_directive(
            level
                .as_str()
                .parse()
                .expect("the log level is a valid filter directive"),
        )
        .from_env_lossy();

    #[cfg(feature = "__profiling")]
    if _node_id == Some(1) {
        use tracing_subscriber::prelude::*;

        let console_layer = console_subscriber::spawn();
        tracing_subscriber::registry()
            .with(console_layer)
            .with(tracing_subscriber::fmt::layer().with_filter(filter))
            .init();
    } else {
        tracing_subscriber::fmt()
            .with_target(true)
            .with_level(true)
            .with_env_filter(filter)
            .init();
    }

    #[cfg(not(feature = "__profiling"))]
    tracing_subscriber::fmt()
        .with_target(true)
        .with_level(true)
        .with_env_filter(filter)
        .init();
}
