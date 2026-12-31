//! TLS do sistema: Schannel no Windows, rustls com o conjunto de CAs do sistema
//! no Linux e no macOS. Não há lista de CAs embutida nem opção de desligar a validação.
use ureq::Agent;
use ureq::config::ConfigBuilder;
use ureq::typestate::AgentScope;

use super::Failure;

#[cfg(windows)]
mod schannel;

#[cfg(windows)]
pub(super) fn agent(config: ConfigBuilder<AgentScope>, _https: bool) -> Result<Agent, Failure> {
    use ureq::unversioned::resolver::DefaultResolver;
    use ureq::unversioned::transport::{ConnectProxyConnector, Connector, TcpConnector};

    let connector = ConnectProxyConnector::default()
        .chain(TcpConnector::default())
        .chain(schannel::SystemTls);
    Ok(Agent::with_parts(
        config.build(),
        connector,
        DefaultResolver::default(),
    ))
}

#[cfg(not(windows))]
pub(super) fn agent(config: ConfigBuilder<AgentScope>, https: bool) -> Result<Agent, Failure> {
    use std::sync::Arc;
    use ureq::tls::{RootCerts, TlsConfig};

    if !https {
        return Ok(config.build().new_agent());
    }
    #[expect(
        deprecated,
        reason = "the replacement is aws-lc-rs, which ADR-014 rules out; ring only lacks post-quantum key exchange"
    )]
    let provider = rustls::crypto::ring::default_provider();
    let tls = TlsConfig::builder()
        .root_certs(RootCerts::from(system_roots().ok_or(Failure::Transport)?))
        .unversioned_rustls_crypto_provider(Arc::new(provider))
        .build();
    Ok(config.tls_config(tls).build().new_agent())
}

/// Primeiro conjunto PEM existente. `SSL_CERT_FILE` atende distribuições como NixOS.
#[cfg(not(windows))]
pub(super) fn system_roots() -> Option<Vec<ureq::tls::Certificate<'static>>> {
    use std::path::PathBuf;
    use ureq::tls::{PemItem, parse_pem};

    const BUNDLES: [&str; 5] = [
        "/etc/ssl/certs/ca-certificates.crt",
        "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
        "/etc/pki/tls/certs/ca-bundle.crt",
        "/etc/ssl/ca-bundle.pem",
        "/etc/ssl/cert.pem",
    ];
    std::env::var_os("SSL_CERT_FILE")
        .map(PathBuf::from)
        .into_iter()
        .chain(BUNDLES.map(PathBuf::from))
        .filter_map(|path| std::fs::read(path).ok())
        .map(|pem| {
            parse_pem(&pem)
                .filter_map(|item| match item {
                    Ok(PemItem::Certificate(cert)) => Some(cert),
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
        .find(|certs| !certs.is_empty())
}
