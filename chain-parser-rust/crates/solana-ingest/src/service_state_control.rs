use super::{ensure_scope, EnsureScopeRequest, Parser, ScopeAdmission};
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
        let started = tokio::time::Instant::now();
        self.authorize(&request)?;
        let request = request.into_inner();
        validate_request_chain(&request.chain_key)?;
        let admission = match (request.expected_reference, request.budget_ms) {
            (None, 0) => None,
            (Some(reference), ms)
                if ms > 0 && ms <= self.parser.config.config.journal.request_timeout_ms =>
            {
                let expected = wc::ref_from_proto(reference)
                    .map_err(|_| Status::invalid_argument("INVALID_POOL_SCOPE_REFERENCE"))?;
                Some(ScopeAdmission {
                    expected,
                    deadline: started + Duration::from_millis(ms),
                })
            }
            _ => return Err(Status::invalid_argument("INVALID_POOL_SCOPE_BUDGET")),
        };
        let work = ensure_scope(
            &self.parser,
            request.chain_key,
            EnsureScopeRequest {
                pool_ids: request.pool_ids,
                expected_online_generation: request.expected_online_generation,
            },
            admission.as_ref(),
        );
        let expired = || Status::deadline_exceeded("POOL_SCOPE_DEADLINE");
        let outcome = match &admission {
            Some(a) => tokio::time::timeout_at(a.deadline, work)
                .await
                .map_err(|_| expired())?,
            None => work.await,
        }
        .map_err(|(status, error)| match status {
            _ if admission
                .as_ref()
                .is_some_and(|a| tokio::time::Instant::now() >= a.deadline) =>
            {
                expired()
            }
            StatusCode::BAD_REQUEST => Status::invalid_argument("INVALID_POOL_SCOPE"),
            StatusCode::NOT_FOUND => Status::not_found(if error.0 == "UNKNOWN_CHAIN" {
                "UNKNOWN_CHAIN"
            } else {
                "POOL_NOT_IN_ADMITTED_CATALOG"
            }),
            StatusCode::CONFLICT => Status::failed_precondition(error.0),
            StatusCode::TOO_MANY_REQUESTS => Status::resource_exhausted("CHAIN_ACTOR_BUSY"),
            StatusCode::FAILED_DEPENDENCY
                if admission.is_some() && error.0 == "POOL_SCOPE_RETAINED" =>
            {
                Status::unavailable("POOL_SCOPE_RETAINED")
            }
            _ if error.0 == "SCOPE_VERSIONED_SOURCE_REQUIRED" => {
                Status::unavailable("SCOPE_VERSIONED_SOURCE_REQUIRED")
            }
            _ => Status::unavailable("POOL_SCOPE_NOT_READY"),
        })?;
        let result = self.reply(wire::StateScopeResult {
            reference: Some(wc::ref_to_proto(&outcome.reference).map_err(state_status)?),
            pool_ids: outcome.pool_ids,
            strict_historical_bank_proof: outcome.strict_historical_bank_proof,
            accepted_reference: admission
                .as_ref()
                .map(|a| wc::ref_to_proto(&a.expected))
                .transpose()
                .map_err(state_status)?,
        })?;
        // Synchronous owner work may finish without yielding to timeout_at.
        super::check_scope_budget(admission.map(|a| a.deadline)).map_err(|_| expired())?;
        Ok(result)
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

#[cfg(test)]
mod tests {
    use super::*;
    use tonic::Code;

    #[tokio::test]
    async fn grpc_scope_requires_the_full_serving_anchor_and_a_bounded_budget() {
        let parser = super::super::scope_tests::fixture("grpc").await;
        let path = parser.config.config.state.path.clone();
        let chain = parser.config.config.chains[0].key.clone();
        let current = parser.current(&chain).unwrap();
        let auth = format!("Bearer {}", parser.config.token);
        let control = Control {
            response_limit: parser.config.config.journal.max_payload_bytes,
            parser,
        };
        let signed = |body| {
            let mut req = Request::new(body);
            req.metadata_mut()
                .insert("authorization", auth.parse().unwrap());
            req
        };
        let anchor = wc::ref_to_proto(&current.reference).unwrap();
        let budget_ms = control.parser.config.config.journal.request_timeout_ms;
        let valid = wire::StateScopeRequest {
            chain_key: chain.clone(),
            pool_ids: vec![current.pools[0].pool_id.clone()],
            expected_online_generation: anchor.online_generation,
            expected_reference: Some(anchor.clone()),
            budget_ms,
        };
        let denied = control
            .ensure_pool_scope(Request::new(valid.clone()))
            .await
            .unwrap_err();
        assert_eq!(denied.code(), Code::Unauthenticated);
        for (reference, budget) in [
            (None, budget_ms),
            (Some(anchor.clone()), 0),
            (Some(anchor.clone()), budget_ms + 1),
            (Some(wire::SnapshotRef::default()), budget_ms),
        ] {
            let request = wire::StateScopeRequest {
                expected_reference: reference,
                budget_ms: budget,
                ..valid.clone()
            };
            let error = control
                .ensure_pool_scope(signed(request))
                .await
                .unwrap_err();
            assert_eq!(error.code(), Code::InvalidArgument);
        }
        for change in 0..6 {
            let mut request = valid.clone();
            let expected = request.expected_reference.as_mut().unwrap();
            match change {
                0 => expected.block.as_mut().unwrap().hash[0] ^= 1,
                1 => expected.journal_seq += 1,
                2 => expected.owner_assignment_version += 1,
                3 => expected.writer_epoch += 1,
                4 => expected.scope_hash[0] ^= 1,
                _ => expected.owner_service.push('X'),
            }
            let error = control
                .ensure_pool_scope(signed(request))
                .await
                .unwrap_err();
            assert_eq!(error.code(), Code::FailedPrecondition);
        }
        let expired = ScopeAdmission {
            expected: current.reference.clone(),
            deadline: tokio::time::Instant::now(),
        };
        let result = ensure_scope(
            &control.parser,
            chain.clone(),
            EnsureScopeRequest {
                pool_ids: valid.pool_ids.clone(),
                expected_online_generation: anchor.online_generation,
            },
            Some(&expired),
        )
        .await;
        assert!(matches!(result, Err((StatusCode::GATEWAY_TIMEOUT, _))));
        let legacy = wire::StateScopeRequest {
            expected_reference: None,
            budget_ms: 0,
            ..valid.clone()
        };
        for body in [legacy, valid] {
            let response = control
                .ensure_pool_scope(signed(body.clone()))
                .await
                .unwrap()
                .into_inner();
            assert_eq!(response.accepted_reference, body.expected_reference);
            assert_eq!(response.reference.as_ref(), Some(&anchor));
            assert_eq!(response.pool_ids, body.pool_ids);
        }
        assert_eq!(
            control.parser.current(&chain).unwrap().reference,
            current.reference
        );
        drop(control);
        std::fs::remove_dir_all(path).unwrap();
    }
}
