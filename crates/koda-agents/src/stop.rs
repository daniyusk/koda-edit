//! Cancelamento de um turno: consultável por flag e aguardável em um `select`.
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crossbeam_channel::{Receiver, Sender, bounded};

/// Lado do worker. O sinal permanece pronto depois do primeiro pedido de parada.
#[derive(Clone, Debug)]
pub struct Stop {
    flag: Arc<AtomicBool>,
    signal: Receiver<Infallible>,
}

impl Stop {
    /// Informa se o turno foi interrompido.
    pub fn requested(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }

    /// Nunca entrega um valor. Desconecta quando o turno é interrompido.
    pub fn signal(&self) -> &Receiver<Infallible> {
        &self.signal
    }

    /// Flag compartilhada com ferramentas que consultam o cancelamento.
    pub fn flag(&self) -> Arc<AtomicBool> {
        self.flag.clone()
    }
}

/// Lado da UI. Descartar também libera quem aguarda o sinal.
#[derive(Debug)]
pub(crate) struct Stopper {
    flag: Arc<AtomicBool>,
    signal: Option<Sender<Infallible>>,
}

impl Stopper {
    pub fn stop(&mut self) {
        self.flag.store(true, Ordering::Release);
        self.signal = None;
    }

    pub fn stopped(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }
}

pub(crate) fn stop_pair() -> (Stopper, Stop) {
    let flag = Arc::new(AtomicBool::new(false));
    let (tx, rx) = bounded(0);
    let stopper = Stopper {
        flag: flag.clone(),
        signal: Some(tx),
    };
    (stopper, Stop { flag, signal: rx })
}
