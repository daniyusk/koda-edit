//! Ferramentas síncronas usadas exclusivamente no worker de Agents.
//!
//! A autorização de cada chamada pertence ao host, que verifica a confiança
//! do workspace antes de oferecer o pedido ao usuário. A aprovação nunca é
//! inferida do JSON escrito pelo modelo.
#![forbid(unsafe_code)]

mod files;
mod process;
mod protocol;

pub use files::Proposal;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Uma chamada solicitada pelo provedor. O nome nunca é usado como executável.
#[derive(Debug, Clone)]
pub struct ToolCall {
    /// Nome registrado pelo host.
    pub name: String,
    /// Objeto JSON já decodificado.
    pub arguments: Value,
}

impl ToolCall {
    fn field(&self, key: &str) -> Result<&str, String> {
        self.arguments
            .get(key)
            .and_then(Value::as_str)
            .ok_or_else(|| format!("Missing string argument: {key}"))
    }

    fn keys(&self, keys: &[&str]) -> Result<(), String> {
        let object = self
            .arguments
            .as_object()
            .ok_or("Arguments must be an object")?;
        if object.len() != keys.len() || !keys.iter().all(|k| object.contains_key(*k)) {
            return Err("Unexpected or missing arguments".into());
        }
        Ok(())
    }

    /// Alvo exibido na autorização: arquivo, busca ou comando completo.
    ///
    /// Não adota rótulos do modelo. Caracteres invisíveis, que poderiam disfarçar o alvo,
    /// aparecem como `�`. Pedidos inválidos ou grandes demais devolvem `None`.
    #[must_use]
    pub fn target(&self) -> Option<String> {
        let text = match self.name.as_str() {
            "run_command" => process::allowed_command(self)
                .map(|(program, args)| format!("{program} {}", args.join(" "))),
            "mcp" => protocol::parameters(self).map(|v| v.to_string()),
            "search" => self.field("query").map(str::to_owned),
            "read_file" | "edit_file" => self.field("path").map(str::to_owned),
            _ => return None,
        };
        text.ok().filter(|s| s.len() <= 1024).map(|s| {
            s.chars()
                .map(|c| if files::invisible(c) { '\u{fffd}' } else { c })
                .collect()
        })
    }
}

/// Esquemas OpenAI. O host filtra as ferramentas por modo e disponibilidade.
#[must_use]
pub fn definitions() -> Value {
    fn function(name: &str, description: &str, properties: Value) -> Value {
        let required: Vec<_> = properties
            .as_object()
            .into_iter()
            .flat_map(|m| m.keys())
            .collect();
        json!({"type":"function","function":{
          "name":name,"description":description,
          "parameters":{"type":"object","properties":properties,"required":required,"additionalProperties":false}
        }})
    }
    let text = json!({"type":"string"});
    Value::Array(vec![
        function(
            "read_file",
            "Read a small UTF-8 file using its workspace-relative path.",
            json!({"path":text}),
        ),
        function(
            "search",
            "Find literal text in workspace files, respecting ignores.",
            json!({"query":text}),
        ),
        function(
            "edit_file",
            "Propose replacing one exact, unique non-empty substring in an existing file. Use its relative path.",
            json!({"path":text,"old":text,"new":text}),
        ),
        function(
            "run_command",
            "Request approval for cargo check, cargo test, cargo fmt --check, git status --short or git diff --stat. Cargo is offline.",
            json!({"program":{"type":"string","enum":["cargo","git"]},"args":{"type":"array","items":text}}),
        ),
        function(
            "mcp",
            "Request one approved tool on the configured local MCP server. Use tool=list with empty arguments for discovery.",
            json!({"tool":text,"arguments":{"type":"object"}}),
        ),
    ])
}

/// Contexto limitado a um workspace. Não inicia processos nem varre o disco ao criar.
#[derive(Debug)]
pub struct Toolbox {
    root: PathBuf,
    cancel: Arc<AtomicBool>,
    mcp: Option<(PathBuf, Vec<String>)>,
}

impl Toolbox {
    /// A raiz deve vir da sessão do editor, nunca do modelo.
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            cancel: Arc::new(AtomicBool::new(false)),
            mcp: None,
        }
    }

    /// Usa o sinal compartilhado da geração corrente. `true` interrompe a operação.
    #[must_use]
    pub fn with_cancel(mut self, cancel: Arc<AtomicBool>) -> Self {
        self.cancel = cancel;
        self
    }

    /// Seleciona um servidor instalado, definido na configuração pessoal do host.
    #[must_use]
    pub fn with_mcp(mut self, program: PathBuf, args: Vec<String>) -> Self {
        self.mcp = Some((program, args));
        self
    }

    fn active(&self) -> Result<(), String> {
        if self.cancel.load(Ordering::Acquire) {
            Err("Cancelled".into())
        } else {
            Ok(())
        }
    }

    /// Executa uma chamada autorizada. Edições sempre seguem o caminho de proposta.
    pub fn execute(&mut self, call: &ToolCall) -> Result<String, String> {
        self.active()?;
        match call.name.as_str() {
            "read_file" => {
                call.keys(&["path"])?;
                let root = self.directory()?;
                let content = files::read(&root, call.field("path")?)?.1;
                Ok(files::limit(&content))
            }
            "search" => {
                call.keys(&["query"])?;
                self.search(call.field("query")?)
            }
            "run_command" => self.command(call),
            "mcp" => self.mcp_request(call),
            _ => Err("Unsupported action. Edits require a separate proposal.".into()),
        }
    }
}

#[cfg(test)]
mod tests;
