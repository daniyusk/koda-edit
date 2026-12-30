//! Transporte de Chat Completions. Uma conexão local nunca recebe credenciais
//! da nuvem. As mensagens de erro não propagam o corpo ou os cabeçalhos da rede.
use std::io::Read;
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, at, bounded, never, select_biased};
use koda_models::Model;
use koda_models::http::{Connection, Failure, HttpUrl, Limits};
use serde_json::Value;

use crate::stream::Decoder;
use crate::{Stop, ToolCall};

const FLUSH: Duration = Duration::from_millis(24);
const CHUNK: usize = 16 * 1024;
const LIMITS: Limits = Limits {
    connect: Duration::from_secs(12),
    idle: Duration::from_secs(90),
    total: Duration::from_secs(300),
};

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

/// Contrato para provedores de modelo. `emit` pode bloquear enquanto a UI não
/// consome, o que propaga a pressão até a leitura da conexão.
pub trait ModelProvider {
    /// Lê uma resposta incremental e só retorna ferramentas completas.
    /// Um pedido de parada encerra a espera com erro, sem aguardar a rede.
    fn complete(
        &self,
        model: &Model,
        body: &Value,
        stop: &Stop,
        emit: impl FnMut(String) -> Result<(), String>,
    ) -> Result<Completion, String>;
}

/// Cliente para Ollama/llama-server e APIs compatíveis com Chat Completions.
#[derive(Clone, Copy, Debug, Default)]
pub struct OpenAiCompatible;

fn endpoint(model: &Model) -> Result<HttpUrl, String> {
    HttpUrl::parse(&format!(
        "{}/chat/completions",
        model.base_url.trim_end_matches('/')
    ))
    .filter(|url| {
        !url.has_query()
            && if model.local {
                url.is_loopback() && model.key_env.is_none()
            } else {
                !url.is_loopback() && url.is_https()
            }
    })
    .ok_or_else(|| {
        "Use a loopback endpoint locally or a credential-free HTTPS URL for cloud.".into()
    })
}

fn api_key(model: &Model) -> Result<Option<String>, String> {
    let Some(env) = &model.key_env else {
        return Ok(None);
    };
    if env.is_empty() || !env.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err("Invalid API key environment variable.".into());
    }
    std::env::var(env)
        .ok()
        .filter(|key| !key.trim().is_empty())
        .map(Some)
        .ok_or_else(|| format!("Set {env} before starting Koda."))
}

type Chunk = Result<Vec<u8>, String>;

/// Leitura em andamento. Descartar fecha o socket e encerra a thread de rede.
struct Incoming {
    connection: Connection,
    chunks: Receiver<Chunk>,
}

impl Drop for Incoming {
    fn drop(&mut self) {
        self.connection.interrupt();
    }
}

fn request(model: &Model, body: &Value) -> Result<Incoming, String> {
    let url = endpoint(model)?;
    let key = api_key(model)?;
    let connection =
        Connection::new(url, LIMITS, false).map_err(|_| "Could not initialize HTTP client.")?;
    let (tx, chunks) = bounded(4);
    let (worker, json, local) = (connection.clone(), body.to_string(), model.local);
    thread::Builder::new()
        .name("koda-agents-net".into())
        .spawn(move || {
            if let Err(error) = receive(&worker, &json, key.as_deref(), local, &tx) {
                let _ = tx.send(Err(error));
            }
        })
        .map_err(|_| "Could not start the network worker.")?;
    Ok(Incoming { connection, chunks })
}

/// Roda na thread de rede. O fim normal é sinalizado pela desconexão do canal.
fn receive(
    connection: &Connection,
    json: &str,
    key: Option<&str>,
    local: bool,
    tx: &Sender<Chunk>,
) -> Result<(), String> {
    let reply = connection
        .post_events(json, key)
        .map_err(|error| match error {
            Failure::Timeout => "Model request timed out.",
            Failure::Transport if local => {
                "Cannot reach the local model. Start the daemon and check the model name."
            }
            Failure::Transport => "Could not connect to the selected provider.",
        })?;
    if !(200..300).contains(&reply.status()) {
        return Err(format!("Model request failed (HTTP {}).", reply.status()));
    }
    let mut reader = reply.into_reader();
    let mut buffer = vec![0; CHUNK];
    loop {
        let length = reader
            .read(&mut buffer)
            .map_err(|_| "Model stream interrupted.")?;
        if length == 0 || tx.send(Ok(buffer[..length].to_vec())).is_err() {
            return Ok(());
        }
    }
}

impl ModelProvider for OpenAiCompatible {
    fn complete(
        &self,
        model: &Model,
        body: &Value,
        stop: &Stop,
        mut emit: impl FnMut(String) -> Result<(), String>,
    ) -> Result<Completion, String> {
        let incoming = request(model, body)?;
        let mut decoder = Decoder::default();
        let mut flush_at = Instant::now() + FLUSH;
        while !decoder.done {
            if !decoder.pending.is_empty()
                && (Instant::now() >= flush_at || decoder.pending.len() >= 2048)
            {
                emit(decoder.take_pending())?;
                flush_at = Instant::now() + FLUSH;
            }
            let flush = if decoder.pending.is_empty() {
                never()
            } else {
                at(flush_at)
            };
            select_biased! {
                recv(stop.signal()) -> _ => return Err("Cancelled.".into()),
                recv(flush) -> _ => {}
                recv(incoming.chunks) -> chunk => match chunk {
                    Ok(chunk) => decoder.push(&chunk?)?,
                    Err(_) => break,
                },
            }
        }
        drop(incoming);
        let (response, last) = decoder.finish()?;
        if !last.is_empty() {
            emit(last)?;
        }
        Ok(response)
    }
}
