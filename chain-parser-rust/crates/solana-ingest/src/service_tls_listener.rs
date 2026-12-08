use axum::serve::Listener;
use futures_util::{future::BoxFuture, stream::FuturesUnordered, StreamExt};
use std::{io, net::SocketAddr, sync::Arc, time::Duration};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{rustls::ServerConfig, server::TlsStream, TlsAcceptor};

const HANDSHAKE_LIMIT: usize = 64;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

type TlsConnection = (TlsStream<TcpStream>, SocketAddr);

pub(super) struct TlsListener {
    tcp: TcpListener,
    acceptor: TlsAcceptor,
    // The listener owns the pending sockets. Axum drops the listener on
    // graceful shutdown, immediately canceling incomplete handshakes.
    handshakes: FuturesUnordered<BoxFuture<'static, Option<TlsConnection>>>,
}

impl TlsListener {
    pub(super) fn new(tcp: TcpListener, config: ServerConfig) -> Self {
        Self {
            tcp,
            acceptor: TlsAcceptor::from(Arc::new(config)),
            handshakes: FuturesUnordered::new(),
        }
    }
}

impl Listener for TlsListener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> TlsConnection {
        loop {
            tokio::select! {
                biased;
                completed = self.handshakes.next(), if !self.handshakes.is_empty() => {
                    if let Some(Some(connection)) = completed {
                        return connection;
                    }
                }
                (tcp, address) = Listener::accept(&mut self.tcp),
                    if self.handshakes.len() < HANDSHAKE_LIMIT =>
                {
                    let handshake = self.acceptor.accept(tcp);
                    let deadline = tokio::time::Instant::now() + HANDSHAKE_TIMEOUT;
                    self.handshakes.push(Box::pin(async move {
                        let stream = tokio::time::timeout_at(deadline, handshake).await.ok()?.ok()?;
                        Some((stream, address))
                    }));
                }
            }
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.tcp.local_addr()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_rustls::rustls::{crypto::ring, server::ResolvesServerCertUsingSni};

    async fn assert_closes(stream: &mut TcpStream) {
        let mut response = Vec::new();
        let mut limited = stream.take(128);
        let read = tokio::time::timeout(Duration::from_secs(2), limited.read_to_end(&mut response))
            .await
            .expect("connection should close before the slow handshake deadline");
        match read {
            Ok(count) => assert!(count < 128),
            Err(error) if error.kind() == io::ErrorKind::ConnectionReset => {}
            Err(error) => panic!("connection should close: {error}"),
        }
        assert!(!response.starts_with(b"HTTP/"));
    }

    #[tokio::test]
    async fn slow_handshake_does_not_block_rejection_or_delay_shutdown() {
        let config = ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(ResolvesServerCertUsingSni::new()));
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = tcp.local_addr().unwrap();
        let mut listener = TlsListener::new(tcp, config);
        let mut slow = TcpStream::connect(address).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while listener.handshakes.is_empty() {
                tokio::select! {
                    biased;
                    _ = listener.accept() => panic!("the first client has not started TLS"),
                    _ = tokio::time::sleep(Duration::from_millis(1)) => {}
                }
            }
        })
        .await
        .expect("the listener should consume the first pending connection");
        assert_eq!(listener.handshakes.len(), 1);

        let mut plaintext = TcpStream::connect(address).await.unwrap();
        plaintext
            .write_all(b"GET / HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        tokio::select! {
            _ = listener.accept() => panic!("plaintext reached the HTTP server"),
            _ = assert_closes(&mut plaintext) => {}
        }
        assert_eq!(listener.handshakes.len(), 1);

        drop(listener);
        assert_closes(&mut slow).await;
    }
}
