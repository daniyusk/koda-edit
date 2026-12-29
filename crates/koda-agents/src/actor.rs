//! A fila de saída é limitada. Só o produtor pode esperar por espaço.
//! Cada permissão possui seu próprio oneshot, sem "sim" reaproveitável.
use std::cell::{Cell, RefCell};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::{Notify, mpsc, oneshot};

use crate::{AgentEvent, AgentState, OpenAiCompatible, Request};

type Wake = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
pub(super) struct Ticket {
    pub cancel: Arc<AtomicBool>,
    signal: Notify,
}

impl Ticket {
    pub fn stopped(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    pub async fn cancelled(&self) {
        if !self.stopped() {
            self.signal.notified().await;
        }
    }
}

enum Action {
    Start(Box<Request>),
    Revert,
}

struct Job {
    action: Action,
    ticket: Arc<Ticket>,
    id: u64,
    epoch: u64,
}

struct Envelope {
    id: u64,
    event: AgentEvent,
    reply: Option<oneshot::Sender<bool>>,
}

pub(super) struct Output<'a> {
    id: u64,
    pub ticket: &'a Ticket,
    events: &'a mpsc::Sender<Envelope>,
    wake: &'a Wake,
}

impl Output<'_> {
    async fn publish(
        &self,
        event: AgentEvent,
        reply: Option<oneshot::Sender<bool>>,
    ) -> Result<(), String> {
        self.events
            .send(Envelope {
                id: self.id,
                event,
                reply,
            })
            .await
            .map_err(|_| "Agent view closed.")?;
        (self.wake)();
        Ok(())
    }

    pub async fn send(&self, event: AgentEvent) -> Result<(), String> {
        self.publish(event, None).await
    }

    pub async fn approve(&self, event: AgentEvent) -> Result<bool, String> {
        let (tx, rx) = oneshot::channel();
        self.publish(event, Some(tx)).await?;
        tokio::select! {
            biased;
            _ = self.ticket.cancelled() => Ok(false),
            result = rx => Ok(result.unwrap_or(false) && !self.ticket.stopped()),
        }
    }
}

/// Porta da UI. Cada instância atende uma conversa e permite um único turno ativo.
/// O host deve chamar reset ao perder a confiança ou trocar o workspace.
pub struct Agent {
    tx: mpsc::Sender<Option<Job>>,
    events: mpsc::Receiver<Envelope>,
    active: RefCell<Option<Arc<Ticket>>>,
    reply: RefCell<Option<oneshot::Sender<bool>>>,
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
        let (tx, rx) = mpsc::channel(2);
        let (events_tx, events) = mpsc::channel(64);
        // Em caso de falha de criação, o receiver fecha e start devolve um erro.
        let _ = std::thread::Builder::new()
            .name("koda-agents".into())
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .max_blocking_threads(3)
                    .build()
                else {
                    return;
                };
                rt.block_on(serve(rx, events_tx, Arc::new(wake)));
            });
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
        let ticket = Arc::new(Ticket::default());
        self.tx
            .try_send(Some(Job {
                action,
                ticket: ticket.clone(),
                id,
                epoch: self.epoch.get(),
            }))
            .map_err(|_| "Agent worker unavailable.")?;
        self.active.replace(Some(ticket));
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
        if let Some(ticket) = self.active.borrow().as_ref() {
            ticket.cancel.store(true, Ordering::Release);
            ticket.signal.notify_one();
        }
        self.reply.take();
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
            } else if self.active.borrow().as_ref().is_some_and(|t| t.stopped())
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

async fn serve(
    mut commands: mpsc::Receiver<Option<Job>>,
    events: mpsc::Sender<Envelope>,
    wake: Wake,
) {
    let mut state = AgentState::default();
    let mut epoch = 0;
    let provider = OpenAiCompatible::new();
    while let Some(job) = commands.recv().await {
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
            ticket: &job.ticket,
            events: &events,
            wake: &wake,
        };
        let result = match job.action {
            Action::Start(req) => match &provider {
                Ok(client) => state.run(*req, client, &out).await,
                Err(e) => Err(e.clone()),
            },
            Action::Revert => state.revert(&out).await,
        };
        if let Err(err) = result
            && !job.ticket.stopped()
        {
            let _ = out.send(AgentEvent::Error(err)).await;
        }
        if out.send(AgentEvent::Done).await.is_err() {
            break;
        }
    }
}
