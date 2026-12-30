//! URL absoluta e canônica. Formas ambíguas são recusadas, nunca reinterpretadas.
use std::net::{Ipv4Addr, Ipv6Addr};

use ureq::http::Uri;

/// Endereço HTTP(S) sem credenciais, fragmento ou segmentos relativos.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpUrl {
    text: String,
    uri: Uri,
}

impl HttpUrl {
    /// Valida o texto sem normalizar: o que foi conferido é o que será acessado.
    pub fn parse(text: &str) -> Option<Self> {
        if !text.bytes().all(|b| b.is_ascii_graphic()) || text.contains(['@', '\\', '#']) {
            return None;
        }
        let uri: Uri = text.parse().ok()?;
        let valid = matches!(uri.scheme_str(), Some("http" | "https"))
            && uri.host().is_some_and(valid_host)
            && uri.port_u16() != Some(0)
            && !uri.path().split('/').any(is_dot_segment);
        valid.then(|| Self {
            text: text.to_owned(),
            uri,
        })
    }

    /// Resolve o cabeçalho `Location`: endereço absoluto ou caminho na mesma origem.
    pub fn join(&self, location: &str) -> Option<Self> {
        if location.starts_with('/') && !location.starts_with("//") {
            let origin = self.text.split('/').take(3).collect::<Vec<_>>().join("/");
            let origin = origin.split('?').next()?;
            return Self::parse(&format!("{origin}{location}"));
        }
        Self::parse(location)
    }

    /// Texto original.
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Conexão com TLS.
    pub fn is_https(&self) -> bool {
        self.uri.scheme_str() == Some("https")
    }

    /// Nome do servidor ou endereço IP.
    pub fn host(&self) -> &str {
        self.uri.host().unwrap_or_default()
    }

    /// Porta explícita.
    pub fn port(&self) -> Option<u16> {
        self.uri.port_u16()
    }

    /// Caminho, sem a consulta.
    pub fn path(&self) -> &str {
        self.uri.path()
    }

    /// Indica uma consulta, mesmo vazia.
    pub fn has_query(&self) -> bool {
        self.text.contains('?')
    }

    /// Somente este computador.
    pub fn is_loopback(&self) -> bool {
        let host = self.host();
        host == "127.0.0.1"
            || host.eq_ignore_ascii_case("localhost")
            || ipv6(host).is_some_and(|ip| ip == Ipv6Addr::LOCALHOST)
    }
}

fn ipv6(host: &str) -> Option<Ipv6Addr> {
    host.strip_prefix('[')?.strip_suffix(']')?.parse().ok()
}

/// Um último rótulo numérico só vale como IPv4 completo. Assim `127.1` ou `0x7f.1`
/// não chegam ao resolvedor do sistema como um apelido de loopback.
fn valid_host(host: &str) -> bool {
    if host.starts_with('[') {
        return ipv6(host).is_some();
    }
    let labels = host.strip_suffix('.').unwrap_or(host);
    let last = labels.rsplit('.').next().unwrap_or_default();
    !labels.is_empty()
        && labels.split('.').all(|label| !label.is_empty())
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        && (!last.starts_with(|c: char| c.is_ascii_digit()) || host.parse::<Ipv4Addr>().is_ok())
}

fn is_dot_segment(segment: &str) -> bool {
    let plain = segment.to_ascii_lowercase().replace("%2e", ".");
    plain == "." || plain == ".."
}
