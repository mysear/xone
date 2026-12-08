use super::{ensure_scope, EnsureScopeRequest, Parser};
use axum::{http::StatusCode, serve::Listener};
use futures_util::stream;
use prost::Message;
use std::{
    future::Future,
    io,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
};
use tokio_rustls::{rustls::ServerConfig, server::TlsStream};
use tonic::{
    transport::{server::Connected, Server},
    Request, Response, Status,
};
use wire::state_control_server::{StateControl, StateControlServer};
use xone_domain::{err, validate_chain, wire, wire_conversion as wc, Result};
use xone_http_tls::TlsListener;

struct Control {
    parser: Parser,
    response_limit: usize,
}

impl Control {
    fn authorize<T>(&self, request: &Request<T>) -> std::result::Result<(), Status> {
        let token = &self.parser.config.token;
        let values = request.metadata().get_all("authorization");
        let mut values = values.iter();
        let presented = values
            .next()
            .and_then(|value| value.as_encoded_bytes().strip_prefix(b"Bearer "));
        if token.is_empty()
            || values.next().is_some()
            || !presented.is_some_and(|value| bool::from(value.ct_eq(token.as_bytes())))
        {
            return Err(Status::unauthenticated("UNAUTHORIZED"));
        }
        Ok(())
    }

    fn reply<M: Message>(&self, message: M) -> std::result::Result<Response<M>, Status> {
        if message.encoded_len() > self.response_limit {
            return Err(Status::resource_exhausted("STATE_CONTROL_RESPONSE_LIMIT"));
        }
        Ok(Response::new(message))
    }
}

fn validate_request_chain(chain: &str) -> std::result::Result<(), Status> {
    validate_chain(chain).map_err(|_| Status::invalid_argument("INVALID_CHAIN_KEY"))
}

fn state_status(error: xone_domain::Error) -> Status {
    match error.0.as_str() {
        "UNKNOWN_CHAIN" => Status::not_found("UNKNOWN_CHAIN"),
        "STATE_CONTROL_RESPONSE_LIMIT" => {
            Status::resource_exhausted("STATE_CONTROL_RESPONSE_LIMIT")
        }
        "SCOPE_READY_REFERENCE_CHANGED" => Status::aborted("SCOPE_READY_REFERENCE_CHANGED"),
        _ => Status::unavailable("STATE_CONTROL_UNAVAILABLE"),
    }
}

#[tonic::async_trait]
impl StateControl for Control {
    async fn get_watermark(
        &self,
        request: Request<wire::StateChainRequest>,
    ) -> std::result::Result<Response<wire::StateWatermark>, Status> {
        self.authorize(&request)?;
        let chain = request.into_inner().chain_key;
        validate_request_chain(&chain)?;
        let snapshot = self
            .parser
            .checked_current(&chain)
            .await
            .map_err(state_status)?;
        self.reply(wire::StateWatermark {
            reference: Some(wc::ref_to_proto(&snapshot.reference).map_err(state_status)?),
            history_gap_archive: snapshot
                .history_gap_archive
                .as_ref()
                .map(|archive| wc::history_gap_archive_to_proto(archive, &chain))
                .transpose()
                .map_err(state_status)?,
            history_gaps: snapshot
                .history_gaps
                .into_iter()
                .map(|gap| wire::HistoryGap {
                    from: gap.from,
                    to: gap.to,
                    reason: gap.reason,
                })
                .collect(),
        })
    }

    async fn get_checkpoint(
        &self,
        request: Request<wire::StateChainRequest>,
    ) -> std::result::Result<Response<wire::OwnerBootstrap>, Status> {
        self.authorize(&request)?;
        let chain = request.into_inner().chain_key;
        validate_request_chain(&chain)?;
        let boot = self
            .parser
            .checked_bootstrap(&chain, |boot| {
                let message = xone_kafka_transport::bootstrap_to_proto(boot)?;
                if message.encoded_len() > self.response_limit {
                    return Err(err("STATE_CONTROL_RESPONSE_LIMIT"));
                }
                Ok(message)
            })
            .await
            .map_err(state_status)?;
        Ok(Response::new(boot))
    }

    async fn ensure_pool_scope(
        &self,
        request: Request<wire::StateScopeRequest>,
    ) -> std::result::Result<Response<wire::StateScopeResult>, Status> {
        self.authorize(&request)?;
        let request = request.into_inner();
        validate_request_chain(&request.chain_key)?;
        let outcome = ensure_scope(
            &self.parser,
            request.chain_key,
            EnsureScopeRequest {
                pool_ids: request.pool_ids,
                expected_online_generation: request.expected_online_generation,
            },
        )
        .await
        .map_err(|(status, error)| match status {
            StatusCode::BAD_REQUEST => Status::invalid_argument("INVALID_POOL_SCOPE"),
            StatusCode::NOT_FOUND => Status::not_found(if error.0 == "UNKNOWN_CHAIN" {
                "UNKNOWN_CHAIN"
            } else {
                "POOL_NOT_IN_ADMITTED_CATALOG"
            }),
            StatusCode::CONFLICT => Status::failed_precondition("POOL_SCOPE_GENERATION_CHANGED"),
            StatusCode::TOO_MANY_REQUESTS => Status::resource_exhausted("CHAIN_ACTOR_BUSY"),
            _ if error.0 == "SCOPE_VERSIONED_SOURCE_REQUIRED" => {
                Status::unavailable("SCOPE_VERSIONED_SOURCE_REQUIRED")
            }
            _ => Status::unavailable("POOL_SCOPE_NOT_READY"),
        })?;
        self.reply(wire::StateScopeResult {
            reference: Some(wc::ref_to_proto(&outcome.reference).map_err(state_status)?),
            pool_ids: outcome.pool_ids,
            strict_historical_bank_proof: outcome.strict_historical_bank_proof,
        })
    }
}

pub(super) async fn serve(
    parser: Parser,
    tcp: TcpListener,
    mut tls: ServerConfig,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    tls.alpn_protocols = vec![b"h2".to_vec()];
    let input_limit = parser.config.config.api.max_body_bytes;
    let response_limit = parser.config.config.journal.max_payload_bytes;
    let timeout = Duration::from_millis(parser.config.config.journal.request_timeout_ms);
    let service = StateControlServer::new(Control {
        parser,
        response_limit,
    })
    .max_decoding_message_size(input_limit)
    .max_encoding_message_size(response_limit);
    let incoming = stream::unfold(TlsListener::new(tcp, tls), |mut listener| async move {
        loop {
            let (stream, _) = listener.accept().await;
            if stream.get_ref().1.alpn_protocol() == Some(b"h2") {
                return Some((Ok::<_, io::Error>(GrpcIo(stream)), listener));
            }
        }
    });
    Server::builder()
        .timeout(timeout)
        .concurrency_limit_per_connection(8)
        .add_service(service)
        .serve_with_incoming_shutdown(incoming, shutdown)
        .await
        .map_err(|_| err("STATE_CONTROL_SERVER_FAILED"))
}

struct GrpcIo(TlsStream<TcpStream>);

impl Connected for GrpcIo {
    type ConnectInfo = ();

    fn connect_info(&self) -> Self::ConnectInfo {}
}

impl AsyncRead for GrpcIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl AsyncWrite for GrpcIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}
