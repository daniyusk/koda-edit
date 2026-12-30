//! Agentes do Koda. O worker só é criado quando o usuário abre uma sessão.
//! A UI enfileira pedidos, recebe instantâneos públicos e decide aprovações.
//! Nenhum callback de renderização espera pela rede, por disco ou por outra thread.

#![forbid(unsafe_code)]

mod actor;
mod history;
mod orchestration;
mod provider;
mod stop;
mod stream;

pub use actor::Agent;
pub use history::AgentState;
pub use koda_agent_tools::ToolCall;
pub use provider::{Completion, ModelProvider, OpenAiCompatible, RequestedTool};
pub use stop::Stop;

use std::path::PathBuf;

/// Capacidades máximas do turno. A confiança do workspace também é verificada.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Pergunta sem ferramentas.
    Ask,
    /// Leitura, busca e propostas de alteração, sempre com aprovação.
    Edit,
    /// Inclui processos e MCP mediante aprovação individual.
    Agent,
    /// Plano público sem execução.
    Plan,
}

/// Pedido explícito, sem coleta implícita de arquivos ou seleção de nuvem.
pub struct Request {
    /// Identificador de correlação da UI.
    pub id: u64,
    /// Instruções e contexto anexado pelo usuário.
    pub prompt: String,
    /// Modo escolhido antes do envio.
    pub mode: Mode,
    /// Modelo e endpoint já selecionados pelo roteador.
    pub model: koda_models::Model,
    /// Diretório do workspace, nunca enviado ao modelo pelo transporte.
    pub root: PathBuf,
    /// Estado de confiança informado pelo host.
    pub trusted: bool,
}

impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Request")
            .field("id", &self.id)
            .field("mode", &self.mode)
            .field("trusted", &self.trusted)
            .finish_non_exhaustive()
    }
}

/// Operação que o agente quer fazer, separada para o host redigir a pergunta.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    /// Nome da ferramenta.
    pub tool: String,
    /// Arquivo, termo de busca ou comando completo.
    pub target: String,
    /// O resultado será enviado a um modelo na nuvem.
    pub cloud: bool,
}

/// Eventos ordenados. Apenas Approval e Diff aceitam resposta, uma única vez.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentEvent {
    /// Etapa pública da operação.
    Status(String),
    /// Texto visível agregado em pequenos lotes.
    Delta(String),
    /// Operação autorizada iniciada.
    Tool(Ask),
    /// Solicitação de autorização com descrição da operação.
    Approval(Ask),
    /// Proposta de escrita aguardando revisão completa.
    Diff {
        /// Caminho relativo.
        path: String,
        /// Alterações no arquivo.
        diff: String,
    },
    /// Resultado de um processo autorizado, já limitado em bytes.
    Output {
        /// Comando executado.
        command: String,
        /// Código de saída, saída padrão e diagnósticos.
        text: String,
    },
    /// Arquivo alterado com sucesso.
    Applied(String),
    /// Última alteração revertida.
    Reverted(String),
    /// Falha sanitizada, sem credenciais ou corpo de erro HTTP.
    Error(String),
    /// Fim do turno ou da reversão, inclusive em caso de erro ou cancelamento.
    Done,
}

#[cfg(test)]
mod tests;
