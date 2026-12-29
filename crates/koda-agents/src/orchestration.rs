//! Loop Contexto → Plano → Execução → Observação → Resposta.
use std::path::PathBuf;

use koda_agent_tools::{Proposal, Toolbox};
use serde_json::json;

use crate::actor::Output;
use crate::history::prefix;
use crate::{AgentEvent, AgentState, Mode, ModelProvider, Request, ToolCall};

const MAX_STEPS: usize = 6;
const MAX_CALLS: usize = 8;

fn enabled(req: &Request, name: &str, mcp: bool) -> bool {
    if !req.trusted || !req.model.tools || !req.root.is_absolute() {
        return false;
    }
    match name {
        "read_file" | "search" | "edit_file" => matches!(req.mode, Mode::Edit | Mode::Agent),
        "run_command" => req.mode == Mode::Agent,
        "mcp" => req.mode == Mode::Agent && mcp,
        _ => false,
    }
}

fn toolbox(root: PathBuf, out: &Output<'_>) -> Toolbox {
    Toolbox::new(root).with_cancel(out.ticket.cancel.clone())
}

async fn blocking<T: Send + 'static>(
    op: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(op)
        .await
        .map_err(|_| "Tool worker unavailable.")?
}

impl AgentState {
    pub(super) async fn run(
        &mut self,
        req: Request,
        provider: &impl ModelProvider,
        out: &Output<'_>,
    ) -> Result<(), String> {
        self.scope(&req);
        if out.ticket.stopped() {
            return Ok(());
        }
        out.send(AgentEvent::Status("Preparing context".into()))
            .await?;
        let mcp = std::env::var_os("KODA_MCP_SERVER")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute());
        let mut tools = koda_agent_tools::definitions();
        let list = tools.as_array_mut().ok_or("Invalid tool registry.")?;
        list.retain(|item| {
            item["function"]["name"]
                .as_str()
                .is_some_and(|name| enabled(&req, name, mcp.is_some()))
        });
        // Heurística conservadora, limitada também em bytes independentemente do modelo.
        let budget = (req.model.context as usize)
            .saturating_mul(2)
            .min(192 * 1024);
        let reserve = if list.is_empty() {
            0
        } else {
            tools.to_string().len()
        };
        let messages = self.messages(&req, budget.saturating_sub(reserve))?;
        let mut body = json!({"model":req.model.model,"messages":messages,"stream":true});
        if reserve > 0 {
            body["tools"] = tools;
        }
        let mut remaining = MAX_CALLS;
        for step in 0..MAX_STEPS {
            if out.ticket.stopped() {
                return Ok(());
            }
            if body.to_string().len() > budget {
                return Err("Context limit reached. Start a shorter request.".into());
            }
            let status = if step > 0 {
                "Reviewing tool result"
            } else if matches!(req.mode, Mode::Plan | Mode::Agent) {
                "Planning"
            } else {
                "Generating"
            };
            out.send(AgentEvent::Status(status.into())).await?;
            let response = tokio::select! {
                biased;
                _ = out.ticket.cancelled() => return Ok(()),
                result = provider.complete(&req.model,&body, |s| out.send(AgentEvent::Delta(s))) => result?,
            };
            if response.calls.is_empty() {
                if !out.ticket.stopped() {
                    self.remember(&req.prompt, &response.answer);
                }
                return Ok(());
            }
            if step + 1 == MAX_STEPS || response.calls.len() > remaining {
                return Err("Agent tool budget reached.".into());
            }
            remaining -= response.calls.len();
            if response
                .calls
                .iter()
                .any(|c| !enabled(&req, &c.call.name, mcp.is_some()))
            {
                return Err("Tool blocked by the current mode or workspace trust.".into());
            }
            let calls: Vec<_> = response.calls.iter().map(|t| json!({
                "id":t.id,"type":"function","function":{"name":t.call.name,"arguments":t.call.arguments.to_string()}
            })).collect();
            let messages = body["messages"]
                .as_array_mut()
                .ok_or("Invalid message history.")?;
            messages.push(json!({"role":"assistant","content":response.answer,"tool_calls":calls}));
            for tool in response.calls {
                if out.ticket.stopped() {
                    return Ok(());
                }
                let result = self.perform(&req, tool.call, mcp.as_ref(), out).await?;
                if out.ticket.stopped() {
                    return Ok(());
                }
                let Some(result) = result else {
                    out.send(AgentEvent::Status("Request rejected".into()))
                        .await?;
                    return Ok(());
                };
                messages.push(json!({"role":"tool","tool_call_id":tool.id,"content":prefix(&result,12 * 1024)}));
            }
        }
        Err("Agent step budget reached.".into())
    }

    async fn perform(
        &mut self,
        req: &Request,
        call: ToolCall,
        mcp: Option<&PathBuf>,
        out: &Output<'_>,
    ) -> Result<Option<String>, String> {
        let description = call.describe();
        if description == "Unsupported or invalid tool request" {
            return Err("Invalid or oversized tool request.".into());
        }
        let mut question = description.clone();
        if call.name == "run_command" || call.name == "mcp" {
            question.push_str(" · Runs a local process.");
        }
        if !req.model.local {
            question.push_str(" · Send the result to the cloud model?");
        }
        if !out.approve(AgentEvent::Approval(question)).await? {
            return Ok(None);
        }
        out.send(AgentEvent::Tool(description)).await?;
        if out.ticket.stopped() {
            return Ok(None);
        }
        let mut tools = toolbox(req.root.clone(), out);
        if call.name == "edit_file" {
            let proposal = blocking(move || tools.propose(&call)).await?;
            if out.ticket.stopped() {
                return Ok(None);
            }
            let path = proposal.path().to_owned();
            let review = AgentEvent::Diff {
                path: path.clone(),
                diff: proposal.diff().to_owned(),
            };
            if !out.approve(review).await? {
                return Ok(None);
            }
            let mut edits = toolbox(req.root.clone(), out);
            self.undo = Some(
                blocking(move || {
                    edits.apply(&proposal)?;
                    Ok(proposal)
                })
                .await?,
            );
            out.send(AgentEvent::Applied(path)).await?;
            Ok(Some("Edit applied.".into()))
        } else {
            if call.name == "mcp" {
                tools = tools.with_mcp(mcp.ok_or("MCP server unavailable.")?.clone(), Vec::new());
            }
            blocking(move || tools.execute(&call)).await.map(Some)
        }
    }

    pub(super) async fn revert(&mut self, out: &Output<'_>) -> Result<(), String> {
        if out.ticket.stopped() {
            return Ok(());
        }
        let root = self
            .undo_root()
            .ok_or("Cannot revert outside a trusted workspace.")?;
        let mut tools = toolbox(root, out);
        let proposal: Proposal = self.undo.as_ref().ok_or("No edit to revert.")?.clone();
        let path = proposal.path().to_owned();
        blocking(move || tools.revert(&proposal)).await?;
        self.undo = None;
        out.send(AgentEvent::Reverted(path)).await
    }
}
