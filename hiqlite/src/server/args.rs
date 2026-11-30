use clap::{Parser, ValueEnum};

#[derive(Debug, Clone, Parser)]
#[clap(author, version, about)]
pub enum Args {
    /// Start a Hiqlite server
    Serve(ArgsConfig),

    /// Start a Hiqlite proxy, which acts as a single connection point for a remote client and
    /// load-balances requests to all cluster nodes.
    Proxy(ArgsProxy),

    /// Generate a new default server config with safe values for testing
    GenerateConfig(ArgsGenerate),

    /// Generate a new default proxy config with safe values for testing
    GenerateProxyConfig,
}

#[derive(Debug, Clone, Parser)]
pub struct ArgsConfig {
    /// If you provide the `node_id` here, it will overwrite the value from the config file
    #[clap(long)]
    pub node_id: Option<u64>,

    /// The optional config file name to parse
    #[clap(short, long, default_value = "$HOME/.hiqlite/hiqlite.toml")]
    pub config_file: String,

    /// Enable SQL statement logging
    #[clap(long)]
    pub log_statements: Option<bool>,

    /// Server Log Level
    #[clap(short, long, default_value = "info")]
    pub log_level: LogLevel,
}

#[derive(Debug, Clone, Parser)]
pub struct ArgsProxy {
    /// The optional config file name to parse
    #[clap(short, long, default_value = "$HOME/.hiqlite/hiqlite-proxy.toml")]
    pub config_file: String,

    /// Server Log Level
    #[clap(short, long, default_value = "info")]
    pub log_level: LogLevel,
}

#[derive(Debug, Clone, Parser)]
pub struct ArgsGenerate {
    /// Set a custom password for the dashboard. If `false`, a random one will be generated.
    #[clap(short, long, default_value = "false")]
    pub password: bool,

    /// Issue insecure authn cookies for the dashboard. Do NOT use in production!
    #[clap(long, default_value = "false")]
    pub insecure_cookie: bool,
}

#[derive(Debug, Clone, ValueEnum)]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

impl LogLevel {
    /// The tracing filter of a node.
    ///
    /// openraft is pinned to `warn` on every level: it logs each message of an election, each vote
    /// and each append of a replication stream, so an unreachable peer, which is a normal event with
    /// the tight default timings, fills a terminal with its own bookkeeping. A node says what it
    /// does about a peer itself, and openraft keeps its warnings and errors.
    ///
    /// `RUST_LOG` fully replaces this filter, so `openraft=info` and `openraft=debug` are one env
    /// var away for a run where you want to see exactly that.
    pub fn as_str(&self) -> &str {
        match self {
            LogLevel::Debug => "debug,openraft=warn",
            LogLevel::Info => "info,openraft=warn",
            LogLevel::Warn => "warn,openraft=warn",
            LogLevel::Error => "error,openraft=warn",
        }
    }
}
