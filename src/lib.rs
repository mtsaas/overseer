pub mod api;
pub mod auth;
pub mod backup;
pub mod config;
pub mod decision;
pub mod domain;
pub mod embeddings;
pub mod hooks;
pub mod mcp;
pub mod ranking;
pub mod service;
pub mod storage;

/// Formats an error together with its entire `std::error::Error::source()` chain.
///
/// This ensures transport errors (such as `reqwest` DNS, TLS, proxy, or TCP failures)
/// always surface their underlying root cause instead of stopping at the top-level
/// `"error sending request for url (...)"` message.
pub fn format_error_chain(err: &(dyn std::error::Error + 'static)) -> String {
    let mut out = err.to_string();
    let mut current = err.source();
    while let Some(source) = current {
        out.push_str(": ");
        out.push_str(&source.to_string());
        current = source.source();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::format_error_chain;
    use std::fmt;

    #[derive(Debug)]
    struct RootErr(&'static str);
    impl fmt::Display for RootErr {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.0)
        }
    }
    impl std::error::Error for RootErr {}

    #[derive(Debug)]
    struct WrapErr(&'static str, RootErr);
    impl fmt::Display for WrapErr {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.0)
        }
    }
    impl std::error::Error for WrapErr {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&self.1)
        }
    }

    #[test]
    fn format_error_chain_includes_nested_sources() {
        let err = WrapErr("outer failure", RootErr("tls unknown issuer"));
        assert_eq!(
            format_error_chain(&err),
            "outer failure: tls unknown issuer"
        );
    }
}

