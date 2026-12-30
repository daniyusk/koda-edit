//! Decodificação incremental de Chat Completions. Nunca interpreta texto livre
//! como uma ferramenta. Argumentos só ficam disponíveis após conclusão válida.
use koda_agent_tools::ToolCall;
use serde_json::Value;

use crate::provider::{Completion, RequestedTool};

const MAX_LINE: usize = 128 * 1024;
const MAX_CALLS: usize = 4;
const MAX_OUTPUT: usize = 128 * 1024;

#[derive(Default)]
struct PartialCall {
    id: String,
    name: String,
    arguments: String,
}

impl PartialCall {
    fn append(&mut self, value: &Value) -> Result<(), String> {
        let id = value["id"].as_str().unwrap_or_default();
        if !id.is_empty() && !self.id.is_empty() && self.id != id {
            return Err("Tool identifier changed mid-stream.".into());
        }
        if self.id.is_empty() {
            self.id.push_str(id);
        }
        let function = &value["function"];
        self.name
            .push_str(function["name"].as_str().unwrap_or_default());
        self.arguments
            .push_str(function["arguments"].as_str().unwrap_or_default());
        if self.id.len() > 200 || self.name.len() > 64 || self.arguments.len() > 64 * 1024 {
            return Err("Tool call exceeds the allowed size.".into());
        }
        Ok(())
    }

    fn finish(self, index: usize) -> Result<RequestedTool, String> {
        let arguments: Value =
            serde_json::from_str(&self.arguments).map_err(|_| "Invalid tool arguments.")?;
        if self.name.is_empty() || !arguments.is_object() {
            return Err("Incomplete tool request.".into());
        }
        Ok(RequestedTool {
            id: if self.id.is_empty() {
                format!("call_{index}")
            } else {
                self.id
            },
            call: ToolCall {
                name: self.name,
                arguments,
            },
        })
    }
}

// Alguns servidores locais misturam marcações de raciocínio em delta.content.
// Guarda somente o possível prefixo de uma tag dividida entre dois eventos.
#[derive(Default)]
struct Filter {
    partial: String,
    close: Option<&'static str>,
}

impl Filter {
    const MARKERS: [(&str, &str); 3] = [
        ("<think>", "</think>"),
        ("<analysis>", "</analysis>"),
        ("<reasoning>", "</reasoning>"),
    ];

    fn push(&mut self, text: &str, visible: &mut String) {
        for c in text.chars() {
            if self.partial.is_empty() && c != '<' {
                if self.close.is_none() {
                    visible.push(c);
                }
                continue;
            }
            self.partial.push(c);
            if let Some(close) = self.close {
                if self.partial == close {
                    self.close = None;
                } else if close.starts_with(&self.partial) {
                    continue;
                } else if c == '<' {
                    self.partial.clear();
                    self.partial.push('<');
                    continue;
                }
            } else if let Some((open, close)) = Self::MARKERS
                .iter()
                .find(|(open, _)| open.starts_with(&self.partial))
            {
                if self.partial != *open {
                    continue;
                }
                self.close = Some(close);
            } else if c == '<' {
                self.partial.pop();
                visible.push_str(&self.partial);
                self.partial.clear();
                self.partial.push('<');
                continue;
            } else {
                visible.push_str(&self.partial);
            }
            self.partial.clear();
        }
    }
}

#[derive(Default)]
pub(super) struct Decoder {
    line: Vec<u8>,
    filter: Filter,
    calls: Vec<PartialCall>,
    pub pending: String,
    sent: String,
    pub done: bool,
    finished: bool,
    bytes: usize,
}

impl Decoder {
    pub fn push(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.bytes = self.bytes.saturating_add(bytes.len());
        if self.bytes > 8 * 1024 * 1024 {
            return Err("Stream size limit reached.".into());
        }
        for line in bytes.split_inclusive(|b| *b == b'\n') {
            if self.done {
                break;
            }
            if self.line.len() + line.len() > MAX_LINE {
                return Err("Oversized SSE event.".into());
            }
            self.line.extend_from_slice(line);
            if line.ends_with(b"\n") {
                self.decode_line()?;
            }
        }
        Ok(())
    }

    fn decode_line(&mut self) -> Result<(), String> {
        let line = std::str::from_utf8(&self.line)
            .map_err(|_| "Invalid UTF-8 stream.")?
            .trim();
        let Some(data) = line.strip_prefix("data:").map(str::trim) else {
            self.line.clear();
            return Ok(());
        };
        if data == "[DONE]" {
            self.done = true;
            self.line.clear();
            return Ok(());
        }
        let packet: Value = serde_json::from_str(data).map_err(|_| "Invalid SSE packet.")?;
        self.line.clear();
        if packet.get("error").is_some() {
            return Err("Provider reported a stream error.".into());
        }
        let Some(choice) = packet["choices"].get(0) else {
            return Ok(());
        };
        if self.finished {
            return Err("Unexpected event after completion.".into());
        }
        let delta = &choice["delta"];
        if let Some(s) = delta["content"].as_str() {
            self.filter.push(s, &mut self.pending);
            if self.sent.len() + self.pending.len() > MAX_OUTPUT {
                return Err("Assistant response too large.".into());
            }
        }
        if let Some(calls) = delta["tool_calls"].as_array() {
            for (i, call) in calls.iter().enumerate() {
                let index = call["index"].as_u64().unwrap_or(i as u64);
                if index >= MAX_CALLS as u64 {
                    return Err("Too many tools in one request.".into());
                }
                let index = index as usize;
                if index >= self.calls.len() {
                    self.calls.resize_with(index + 1, PartialCall::default);
                }
                self.calls[index].append(call)?;
            }
        }
        if let Some(reason) = choice["finish_reason"].as_str() {
            if !matches!(reason, "stop" | "tool_calls") {
                return Err("Response was cut short. No partial tool calls were executed.".into());
            }
            self.finished = true;
        }
        Ok(())
    }

    pub fn take_pending(&mut self) -> String {
        self.sent.push_str(&self.pending);
        std::mem::take(&mut self.pending)
    }

    pub fn finish(mut self) -> Result<(Completion, String), String> {
        if !self.line.is_empty() && !self.done {
            self.decode_line()?;
        }
        if !self.finished && (!self.done || !self.calls.is_empty()) {
            return Err("Provider disconnected before finishing.".into());
        }
        if self.filter.close.is_none() {
            self.pending.push_str(&self.filter.partial);
        }
        let last = self.take_pending();
        let calls = self
            .calls
            .into_iter()
            .enumerate()
            .map(|(index, call)| call.finish(index))
            .collect::<Result<Vec<_>, _>>()?;
        if self.sent.is_empty() && calls.is_empty() {
            return Err("No public response from model.".into());
        }
        Ok((
            Completion {
                answer: self.sent,
                calls,
            },
            last,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn handles_every_byte_boundary_and_strips_nonpublic_fields() {
        let wire = concat!(
            ": heartbeat\r\n",
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"private\",\"content\":\"α<th\"}}]}\r\n\r\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"ink>foo</thi\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"nk>🦀\",\"tool_calls\":[{\"index\":0,\"id\":\"ab\",\"function\":{\"name\":\"search\",\"arguments\":\"{\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let mut stream = Decoder::default();
        for b in wire.as_bytes() {
            stream.push(&[*b]).unwrap();
        }
        let (response, flushed) = stream.finish().unwrap();
        assert_eq!(flushed, "α🦀");
        assert_eq!(response.answer, flushed);
        assert_eq!(response.calls[0].id, "ab");
        assert_eq!(response.calls[0].call.name, "search");
    }

    #[test]
    fn rejects_partial_calls_and_oversized_frames() {
        let mut stream = Decoder::default();
        stream
            .push(b"data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n")
            .unwrap();
        assert!(stream.finish().is_err());
        assert!(Decoder::default().push(&vec![0; MAX_LINE + 1]).is_err());
    }
}
