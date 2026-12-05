//! Identify transient transport failures before mapping to local, sanitized API errors.

use std::{error::Error, fmt, io};

// Keep DNS failures distinct from TLS/configuration failures. The system
// resolver may not have a usable route or working name server while offline.
pub(crate) struct SystemResolver;

#[derive(Debug)]
struct LookupFailed;

impl fmt::Display for LookupFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("System name resolution failed")
    }
}
impl Error for LookupFailed {}

impl reqwest::dns::Resolve for SystemResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let addresses: Vec<_> = tokio::net::lookup_host((name.as_str(), 0))
                .await
                .map_err(|_| LookupFailed)?
                .collect();
            if addresses.is_empty() {
                return Err(LookupFailed.into());
            }
            Ok(Box::new(addresses.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

pub(crate) fn is_transient_status(status: u16) -> bool {
    // Rate limiting and permanent HTTP failures are not connectivity outages.
    matches!(status, 408 | 500 | 502..=504)
}

pub(crate) fn is_transient_error(error: &reqwest::Error) -> bool {
    if error.is_timeout() {
        return true;
    }
    // Read the typed cause only. TLS validation and malformed HTTP are not
    // transient, while a peer closing before a complete HTTP message can be.
    let mut cause = error.source();
    while let Some(source) = cause {
        if source.is::<LookupFailed>()
            || source
                .downcast_ref::<hyper::Error>()
                .is_some_and(hyper::Error::is_incomplete_message)
            || source.downcast_ref::<io::Error>().is_some_and(|error| {
                matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionReset
                        | io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::ConnectionRefused
                        | io::ErrorKind::NetworkDown
                        | io::ErrorKind::NetworkUnreachable
                        | io::ErrorKind::HostUnreachable
                        | io::ErrorKind::NotConnected
                        | io::ErrorKind::BrokenPipe
                        | io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::TimedOut
                )
            })
        {
            return true;
        }
        cause = source.source();
    }
    false
}
