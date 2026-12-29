//! Transporte de Chat Completions. Uma conexão local nunca recebe credenciais
//! da nuvem. As mensagens de erro não propagam o corpo ou os cabeçalhos da rede.
use std::time::Duration;

use koda_models::Model;
use reqwest::{Client, Url};
use serde_json::Value;
use tokio::time::Instant;

use crate::ToolCall;
use crate::stream::Decoder;

const FLUSH: Duration = Duration::from_millis(24);

/// Chamada estruturada correlacionada com uma observação.
#[derive(Debug)]
pub struct RequestedTool {
    /// Identificador para a mensagem de retorno.
    pub id: String,
    /// Argumentos validados como um objeto, ainda sem autorização para execução.
    pub call: ToolCall,
}

/// Resposta de um passo, incluindo o texto público já publicado em deltas.
#[derive(Debug)]
pub struct Completion {
    /// Texto final.
    pub answer: String,
    /// Chamadas a validar contra a política do turno.
    pub calls: Vec<RequestedTool>,
}

/// Contrato assíncrono para provedores de modelo. A publicação assíncrona de
/// deltas propaga a pressão da UI até a leitura da conexão.
pub trait ModelProvider {
    /// Lê uma resposta incremental e só retorna ferramentas completas.
    fn complete<F: Future<Output = Result<(), String>>>(
        &self,
        model: &Model,
        body: &Value,
        emit: impl FnMut(String) -> F,
    ) -> impl Future<Output = Result<Completion, String>>;
}

/// Cliente para Ollama/llama-server e APIs compatíveis com Chat Completions.
#[derive(Debug)]
pub struct OpenAiCompatible {
    client: Client,
}

impl OpenAiCompatible {
    /// Inicializa o transporte sem sondar ou baixar modelos.
    pub fn new() -> Result<Self, String> {
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .connect_timeout(Duration::from_secs(12))
            .read_timeout(Duration::from_secs(90))
            .timeout(Duration::from_secs(300))
            .build()
            .map_err(|_| "Could not initialize HTTP client.")?;
        Ok(Self { client })
    }

    fn endpoint(model: &Model) -> Result<Url, String> {
        let url = Url::parse(&format!(
            "{}/chat/completions",
            model.base_url.trim_end_matches('/')
        ))
        .map_err(|_| "Invalid model endpoint.")?;
        let loopback = matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
        let valid = if model.local {
            loopback && matches!(url.scheme(), "http" | "https") && model.key_env.is_none()
        } else {
            !loopback && url.scheme() == "https"
        };
        if !valid
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || url.query().is_some()
            || url.host_str().is_none()
        {
            return Err(
                "Use a loopback endpoint locally or a credential-free HTTPS URL for cloud.".into(),
            );
        }
        Ok(url)
    }

    async fn connect(&self, model: &Model, body: &Value) -> Result<reqwest::Response, String> {
        let mut request = self
            .client
            .post(Self::endpoint(model)?)
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .json(body);
        if let Some(env) = &model.key_env {
            if env.is_empty() || !env.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                return Err("Invalid API key environment variable.".into());
            }
            let key = std::env::var(env)
                .ok()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| format!("Set {env} before starting Koda."))?;
            request = request.bearer_auth(key);
        }
        let response = request.send().await.map_err(|error| {
            if error.is_timeout() {
                "Model request timed out."
            } else if model.local {
                "Cannot reach the local model. Start the daemon and check the model name."
            } else {
                "Could not connect to the selected provider."
            }
        })?;
        if !response.status().is_success() {
            return Err(format!(
                "Model request failed (HTTP {}).",
                response.status().as_u16()
            ));
        }
        Ok(response)
    }
}

impl ModelProvider for OpenAiCompatible {
    async fn complete<F: Future<Output = Result<(), String>>>(
        &self,
        model: &Model,
        body: &Value,
        mut emit: impl FnMut(String) -> F,
    ) -> Result<Completion, String> {
        let mut response = self.connect(model, body).await?;
        let mut decoder = Decoder::default();
        let mut flush_at = Instant::now() + FLUSH;
        while !decoder.done {
            if !decoder.pending.is_empty()
                && (Instant::now() >= flush_at || decoder.pending.len() >= 2048)
            {
                emit(decoder.take_pending()).await?;
                flush_at = Instant::now() + FLUSH;
            }
            let chunk = tokio::select! {
                biased;
                _ = tokio::time::sleep_until(flush_at), if !decoder.pending.is_empty() => continue,
                chunk = response.chunk() => chunk.map_err(|_| "Model stream interrupted.")?,
            };
            let Some(chunk) = chunk else {
                break;
            };
            decoder.push(&chunk)?;
            tokio::task::yield_now().await;
        }
        let (response, last) = decoder.finish()?;
        if !last.is_empty() {
            emit(last).await?;
        }
        Ok(response)
    }
}
