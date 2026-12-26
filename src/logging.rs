//! Tracing setup shared by all bots.

use tracing_subscriber::EnvFilter;

/// Install the fmt subscriber.
///
/// matrix-sdk logs full sync bodies and crypto internals at info/debug; at
/// that volume it rotates the bot's own (much rarer) logs out of a capped
/// container log. By default the bot crate logs at `info` and the SDK at
/// `warn`. `RUST_LOG` overrides this entirely (so an image must not set it).
///
/// `crate_name` is the bot's crate name with underscores, e.g. `quiz_bot`.
pub fn init(crate_name: &str) {
    init_crates(&[crate_name]);
}

/// [`init`] for a bot made of more than one crate (its own and a library crate of its
/// workspace): each of `crate_names` logs at `info`.
pub fn init_crates(crate_names: &[&str]) {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(default_filter(crate_names)));
    tracing_subscriber::fmt().with_env_filter(filter).init();
}

/// The bot's crates and mxbot-common at `info`, everything else (the SDK first of all) at
/// `warn`.
fn default_filter(crate_names: &[&str]) -> String {
    let mut filter = String::new();
    for name in crate_names {
        filter.push_str(name);
        filter.push_str("=info,");
    }
    filter.push_str(
        "mxbot_common=info,matrix_sdk=warn,matrix_sdk_crypto=warn,matrix_sdk_base=warn,warn",
    );
    filter
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_filter_names_every_crate_of_the_bot_and_keeps_the_sdk_quiet() {
        assert_eq!(
            default_filter(&["quiz_bot"]),
            "quiz_bot=info,mxbot_common=info,matrix_sdk=warn,matrix_sdk_crypto=warn,\
             matrix_sdk_base=warn,warn"
        );
        let filter = default_filter(&["updates_bot", "updates_engine"]);
        assert!(filter.starts_with("updates_bot=info,updates_engine=info,mxbot_common=info,"));
        // what the bot installs: the filter parses
        assert!(filter.parse::<EnvFilter>().is_ok());
    }
}
