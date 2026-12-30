//! A fila de saída é limitada. Só o produtor pode esperar por espaço.
//! Cada permissão possui seu próprio canal de uso único, sem "sim" reaproveitável.
use std::cell::{Cell, RefCell};
use std::sync::Arc;

use crossbeam_channel::{Receiver, Sender, bounded, select_biased};

use crate::stop::{Stop, Stopper, stop_pair};
use crate::{AgentEvent, AgentState, OpenAiCompatible, Request};

type Wake = Arc<dyn Fn() + Send + Sync>;

enum Action {
    Start(Box<Request>),
    Revert,
}

struct Job {
    action: Action,
    stop: Stop,
    id: u64,
    epoch: u64,
}

struct Envelope {
    id: u64,
    event: AgentEvent,
    reply: Option<Sender<bool>>,
}

pub(super) struct Output<'a> {
    id: u64,
    pub stop: &'a Stop,
    events: &'a Sender<Envelope>,
    wake: &'a Wake,
}

impl Output<'_> {
    fn publish(&self, event: AgentEvent, reply: Option<Sender<bool>>) -> Result<(), String> {
        self.events
            .send(Envelope {
                id: self.id,
                event,
                reply,
            })
            .map_err(|_| "Agent view closed.")?;
        (self.wake)();
        Ok(())
    }

    pub fn send(&self, event: AgentEvent) -> Result<(), String> {
        self.publish(event, None)
    }

    pub fn approve(&self, event: AgentEvent) -> Result<bool, String> {
        let (tx, rx) = bounded(1);
        self.publish(event, Some(tx))?;
        select_biased! {
            recv(self.stop.signal()) -> _ => Ok(false),
            recv(rx) -> answer => Ok(answer.unwrap_or(false) && !self.stop.requested()),
        }
    }
}

/// Porta da UI. Cada instância atende uma conversa e permite um único turno ativo.
/// O host deve chamar reset ao perder a confiança ou trocar o workspace.
pub struct Agent {
    tx: Sender<Option<Job>>,
    events: Receiver<Envelope>,
    active: RefCell<Option<Stopper>>,
    reply: RefCell<Option<Sender<bool>>>,
    last: Cell<Option<u64>>,
    epoch: Cell<u64>,
}

impl std::fmt::Debug for Agent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Agent")
            .field("last", &self.last.get())
            .finish_non_exhaustive()
    }
}

impl Agent {
    /// Cria uma thread dedicada. O callback apenas acorda o loop de eventos.
    pub fn spawn(wake: impl Fn() + Send + Sync + 'static) -> Self {
        let (tx, rx) = bounded(2);
        let (events_tx, events) = bounded(64);
        // Em caso de falha de criação, o receiver fecha e start devolve um erro.
        let _ = std::thread::Builder::new()
            .name("koda-agents".into())
            .spawn(move || serve(&rx, &events_tx, &(Arc::new(wake) as Wake)));
        Self {
            tx,
            events,
            active: RefCell::default(),
            reply: RefCell::default(),
            last: Cell::new(None),
            epoch: Cell::new(0),
        }
    }

    fn enqueue(&self, id: u64, action: Action) -> Result<(), String> {
        if self.active.borrow().is_some() {
            return Err("Wait for the previous turn to finish.".into());
        }
        let (stopper, stop) = stop_pair();
        self.tx
            .try_send(Some(Job {
                action,
                stop,
                id,
                epoch: self.epoch.get(),
            }))
            .map_err(|_| "Agent worker unavailable.")?;
        self.active.replace(Some(stopper));
        self.last.set(Some(id));
        Ok(())
    }

    /// Inicia uma requisição sem I/O na thread chamadora.
    pub fn start(&self, request: Request) -> Result<(), String> {
        if request.prompt.trim().is_empty() || request.prompt.len() > 64 * 1024 {
            return Err("Enter a prompt of at most 64 KiB.".into());
        }
        self.enqueue(request.id, Action::Start(Box::new(request)))
    }

    /// Autoriza ou recusa apenas a solicitação que a UI acabou de receber.
    pub fn respond(&self, accept: bool) -> Result<(), String> {
        self.reply
            .take()
            .ok_or("No approval pending.")?
            .send(accept)
            .map_err(|_| "Approval expired.".into())
    }

    /// Solicita reversão da última edição desta sessão, com verificação de conflito.
    pub fn revert(&self) -> Result<(), String> {
        self.enqueue(self.last.get().ok_or("No edit to revert.")?, Action::Revert)
    }

    /// Interrompe a geração e revoga imediatamente a autorização pendente.
    pub fn stop(&self) {
        if let Some(stopper) = self.active.borrow_mut().as_mut() {
            stopper.stop();
        }
        self.reply.take();
    }

    /// Encerra deterministicamente o turno ativo e fecha os canais do worker de agentes.
    pub fn shutdown(self) {
        self.stop();
        drop(self);
    }

    /// Isola o próximo turno, inclusive se a fila de controle estiver cheia.
    pub fn reset(&self) {
        self.stop();
        self.epoch.set(self.epoch.get().wrapping_add(1));
        self.last.set(None);
        let _ = self.tx.try_send(None);
    }

    /// Consume um evento sem esperar. Drene até None ou reprograme a próxima leitura.
    pub fn try_recv(&mut self) -> Option<(u64, AgentEvent)> {
        while let Ok(envelope) = self.events.try_recv() {
            let event = envelope.event;
            if event == AgentEvent::Done {
                self.active.take();
                self.reply.take();
            } else if self.active.borrow().as_ref().is_some_and(Stopper::stopped)
                && (self.last.get().is_none()
                    || !matches!(event, AgentEvent::Applied(_) | AgentEvent::Reverted(_)))
            {
                continue;
            }
            if let Some(reply) = envelope.reply {
                self.reply.replace(Some(reply));
            }
            return Some((envelope.id, event));
        }
        None
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        self.stop();
    }
}

fn serve(commands: &Receiver<Option<Job>>, events: &Sender<Envelope>, wake: &Wake) {
    let mut state = AgentState::default();
    let mut epoch = 0;
    while let Ok(job) = commands.recv() {
        let Some(job) = job else {
            state = AgentState::default();
            continue;
        };
        if job.epoch != epoch {
            state = AgentState::default();
            epoch = job.epoch;
        }
        let out = Output {
            id: job.id,
            stop: &job.stop,
            events,
            wake,
        };
        let result = match job.action {
            Action::Start(req) => state.run(*req, &OpenAiCompatible, &out),
            Action::Revert => state.revert(&out),
        };
        if let Err(err) = result
            && !job.stop.requested()
        {
            let _ = out.send(AgentEvent::Error(err));
        }
        if out.send(AgentEvent::Done).is_err() {
            break;
        }
    }
}
