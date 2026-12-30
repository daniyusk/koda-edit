//! Adaptador entre o transporte do ureq e o Schannel. O Windows negocia o protocolo,
//! valida a cadeia e confere o nome do servidor.
use std::io::{self, Read, Write};

use schannel::schannel_cred::{Direction, Protocol, SchannelCred};
use schannel::tls_stream::{Builder, HandshakeError, TlsStream};
use ureq::Error;
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, Either, LazyBuffers, NextTimeout, Transport,
    TransportAdapter,
};

#[derive(Debug)]
pub(super) struct SystemTls;

impl<In: Transport> Connector<In> for SystemTls {
    type Out = Either<In, SystemTlsTransport>;

    fn connect(
        &self,
        details: &ConnectionDetails,
        chained: Option<In>,
    ) -> Result<Option<Self::Out>, Error> {
        let Some(inner) = chained else {
            return Ok(None);
        };
        if !details.needs_tls() || inner.is_tls() {
            return Ok(Some(Either::A(inner)));
        }
        let host = details.uri.host().ok_or(Error::HostNotFound)?;
        let mut adapter = TransportAdapter::new(inner.boxed(), details.current_time.clone());
        adapter.set_timeout(details.timeout);
        let stream = Builder::new()
            .domain(host.trim_matches(['[', ']']))
            .connect(credentials()?, adapter)
            .map_err(|error| match error {
                HandshakeError::Failure(error) => Error::from(error),
                HandshakeError::Interrupted(_) => io::Error::from(io::ErrorKind::WouldBlock).into(),
            })?;
        let buffers = LazyBuffers::new(
            details.config.input_buffer_size(),
            details.config.output_buffer_size(),
        );
        Ok(Some(Either::B(SystemTlsTransport { buffers, stream })))
    }
}

/// Edições antigas do Windows recusam TLS 1.3 no cliente. Nunca aceita menos que 1.2.
fn credentials() -> io::Result<SchannelCred> {
    let acquire = |protocols: &[Protocol]| {
        SchannelCred::builder()
            .enabled_protocols(protocols)
            .acquire(Direction::Outbound)
    };
    acquire(&[Protocol::Tls12, Protocol::Tls13]).or_else(|_| acquire(&[Protocol::Tls12]))
}

pub(super) struct SystemTlsTransport {
    buffers: LazyBuffers,
    stream: TlsStream<TransportAdapter>,
}

impl std::fmt::Debug for SystemTlsTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SystemTlsTransport").finish_non_exhaustive()
    }
}

impl Transport for SystemTlsTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), Error> {
        self.stream.get_mut().set_timeout(timeout);
        self.stream.write_all(&self.buffers.output()[..amount])?;
        Ok(())
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, Error> {
        self.stream.get_mut().set_timeout(timeout);
        let amount = self.stream.read(self.buffers.input_append_buf())?;
        self.buffers.input_appended(amount);
        Ok(amount > 0)
    }

    fn is_open(&mut self) -> bool {
        self.stream.get_mut().get_mut().is_open()
    }

    fn is_tls(&self) -> bool {
        true
    }
}
