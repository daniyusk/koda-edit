//! HTTP/1.1 bloqueante para workers, com interrupção imediata por outra thread.
//! Cada `Connection` atende um único destino e nunca segue redirecionamentos sozinha.
//! A validação de certificados usa a confiança do sistema operacional.
use std::io::Read;
use std::time::Duration;

use ureq::config::AutoHeaderValue;
use ureq::{Agent, Body, Error, Proxy, http::Response};

mod tls;
mod url;

pub use url::HttpUrl;

/// Prazos de uma troca. O total também limita a leitura do corpo.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Resolução de nome, conexão TCP e negociação TLS.
    pub connect: Duration,
    /// Maior silêncio aceito do servidor.
    pub idle: Duration,
    /// Duração completa.
    pub total: Duration,
}

/// Falha sem URL, cabeçalho ou corpo, segura para exibir.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// Um dos prazos venceu.
    Timeout,
    /// Destino inacessível, certificado recusado, protocolo inválido ou interrupção.
    Transport,
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        match error {
            Error::Timeout(_) => Self::Timeout,
            _ => Self::Transport,
        }
    }
}

/// Um destino com prazos próprios. Clones compartilham a mesma interrupção.
#[derive(Clone, Debug)]
pub struct Connection {
    agent: Agent,
    url: HttpUrl,
}

impl Connection {
    /// Prepara o destino sem acessar a rede. O proxy do ambiente é opcional.
    pub fn new(url: HttpUrl, limits: Limits, env_proxy: bool) -> Result<Self, Failure> {
        let config = Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .max_idle_connections(0)
            .user_agent(AutoHeaderValue::None)
            .proxy(env_proxy.then(Proxy::try_from_env).flatten())
            .timeout_resolve(Some(limits.connect))
            .timeout_connect(Some(limits.connect))
            .timeout_per_read(Some(limits.idle))
            .timeout_global(Some(limits.total));
        let agent = tls::agent(config, url.is_https())?;
        Ok(Self { agent, url })
    }

    /// Lê o destino.
    pub fn get(&self) -> Result<Reply, Failure> {
        Ok(Reply(self.agent.get(self.url.as_str()).call()?))
    }

    /// Envia JSON e aceita uma resposta em eventos.
    pub fn post_events(&self, json: &str, bearer: Option<&str>) -> Result<Reply, Failure> {
        let mut request = self
            .agent
            .post(self.url.as_str())
            .header("content-type", "application/json")
            .header("accept", "text/event-stream");
        if let Some(key) = bearer {
            request = request.header("authorization", format!("Bearer {key}"));
        }
        Ok(Reply(request.send(json)?))
    }

    /// Fecha o socket, mesmo com outra thread bloqueada nele, e recusa novos pedidos.
    /// Resolução de nome e conexão TCP em curso terminam sozinhas em até `connect`.
    pub fn interrupt(&self) {
        self.agent.clone().shutdown();
    }
}

/// Cabeçalho recebido e corpo ainda não lido.
#[derive(Debug)]
pub struct Reply(Response<Body>);

impl Reply {
    /// Código HTTP.
    pub fn status(&self) -> u16 {
        self.0.status().as_u16()
    }

    /// Tamanho anunciado, quando houver.
    pub fn length(&self) -> Option<u64> {
        self.0.body().content_length()
    }

    /// Destino de um redirecionamento, ainda sem validação de política.
    pub fn location(&self) -> Option<&str> {
        (300..400)
            .contains(&self.status())
            .then(|| self.0.headers().get("location")?.to_str().ok())
            .flatten()
    }

    /// Corpo incremental: entrega o que já chegou, sem esperar o buffer encher.
    pub fn into_reader(self) -> impl Read + Send + 'static {
        self.0.into_body().into_reader()
    }
}

#[cfg(test)]
mod tests;
