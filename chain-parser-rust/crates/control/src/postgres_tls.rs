use std::{
    collections::BTreeMap,
    fs::{self, File},
    future::Future,
    io::{self, Read},
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    task::{Context, Poll},
};

use rustls::{
    client::{ResolvesClientCert, Resumption},
    pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer, ServerName},
    sign::CertifiedKey,
    ClientConfig, RootCertStore, SignatureScheme,
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_postgres::{
    config::{Host, SslMode, TargetSessionAttrs},
    tls::{ChannelBinding, MakeTlsConnect, TlsConnect, TlsStream},
    Config,
};
use tokio_rustls::{client, TlsConnector};
use xone_domain::{err, Result};

const MAX_TLS_FILE_BYTES: usize = 1 << 20;

#[derive(Clone)]
pub(super) struct ConnectionConfig {
    pub(super) postgres: Config,
    pub(super) tls: Option<VerifiedTls>,
}

impl ConnectionConfig {
    pub(super) fn parse(dsn: &str, allow_plaintext: bool, secret_dir: &Path) -> Result<Self> {
        if let Ok(mut postgres) = dsn.parse::<Config>() {
            if postgres.get_ssl_mode() == SslMode::Disable {
                if !allow_plaintext
                    || postgres.get_hosts().is_empty()
                    || postgres.get_dbname().is_none_or(str::is_empty)
                    || postgres.get_user().is_none_or(str::is_empty)
                {
                    return Err(err("CONTROL_EXPLICIT_DEVELOPMENT_DSN_REQUIRED"));
                }
                postgres.target_session_attrs(TargetSessionAttrs::ReadWrite);
                return Ok(Self {
                    postgres,
                    tls: None,
                });
            }
        }
        if allow_plaintext {
            return Err(err("CONTROL_EXPLICIT_DEVELOPMENT_DSN_REQUIRED"));
        }

        let (authority, _) = dsn
            .split_once('?')
            .ok_or_else(|| err("CONTROL_TLS_VERIFY_FULL_REQUIRED"))?;
        if !(dsn.starts_with("postgres://") || dsn.starts_with("postgresql://"))
            || dsn.chars().any(|c| c.is_ascii_control() || c == ' ')
        {
            return Err(err("CONTROL_DSN_INVALID"));
        }
        let uri = url::Url::parse(dsn).map_err(|_| err("CONTROL_DSN_INVALID"))?;
        if uri.fragment().is_some() {
            return Err(err("CONTROL_DSN_INVALID"));
        }
        let mut parameters = BTreeMap::new();
        for (name, value) in uri.query_pairs() {
            if !matches!(
                name.as_ref(),
                "sslmode" | "sslrootcert" | "sslcert" | "sslkey" | "password"
            ) || parameters.insert(name, value).is_some()
            {
                return Err(err("CONTROL_DSN_UNSUPPORTED_PARAMETER"));
            }
        }
        if parameters
            .get("sslmode")
            .is_none_or(|mode| mode.as_ref() != "verify-full")
        {
            return Err(err("CONTROL_TLS_VERIFY_FULL_REQUIRED"));
        }
        let mut postgres = authority
            .parse::<Config>()
            .map_err(|_| err("CONTROL_DSN_INVALID"))?;
        let [Host::Tcp(host)] = postgres.get_hosts() else {
            return Err(err("CONTROL_TLS_HOST_REQUIRED"));
        };
        ServerName::try_from(host.as_str()).map_err(|_| err("CONTROL_TLS_HOST_REQUIRED"))?;
        if postgres.get_user().is_none_or(str::is_empty)
            || postgres.get_dbname().is_none_or(str::is_empty)
            || !matches!(postgres.get_ports(), [port] if *port != 0)
        {
            return Err(err("CONTROL_DSN_INVALID"));
        }
        if let Some(password) = parameters.get("password") {
            if postgres.get_password().is_some() {
                return Err(err("CONTROL_DSN_UNSUPPORTED_PARAMETER"));
            }
            postgres.password(password.as_bytes());
        }
        let tls_path = |name: &str| {
            let value = parameters
                .get(name)
                .filter(|value| !value.is_empty() && !value.contains('\0'))
                .ok_or_else(|| err("CONTROL_TLS_FILES_REQUIRED"))?;
            let path = PathBuf::from(value.as_ref());
            Ok::<_, xone_domain::Error>(secret_dir.join(path))
        };
        let tls = VerifiedTls::load(
            &tls_path("sslrootcert")?,
            &tls_path("sslcert")?,
            &tls_path("sslkey")?,
        )?;
        // tokio-postgres supplies the PostgreSQL handshake. rustls supplies the
        // hostname and certificate verification for every connection.
        postgres.ssl_mode(SslMode::Require);
        postgres.target_session_attrs(TargetSessionAttrs::ReadWrite);
        Ok(Self {
            postgres,
            tls: Some(tls),
        })
    }
}

#[derive(Clone)]
pub(super) struct VerifiedTls(Arc<ClientConfig>);

impl VerifiedTls {
    fn load(ca: &Path, certificate: &Path, private_key: &Path) -> Result<Self> {
        let mut roots = RootCertStore::empty();
        let ca_bytes = read_pem(ca)?;
        for cert in CertificateDer::pem_slice_iter(&ca_bytes) {
            roots
                .add(cert.map_err(|_| err("CONTROL_TLS_CA_INVALID"))?)
                .map_err(|_| err("CONTROL_TLS_CA_INVALID"))?;
        }
        if roots.is_empty() {
            return Err(err("CONTROL_TLS_CA_INVALID"));
        }
        let cert_bytes = read_pem(certificate)?;
        let chain = CertificateDer::pem_slice_iter(&cert_bytes)
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|_| err("CONTROL_TLS_CLIENT_IDENTITY_INVALID"))?;
        let key_bytes = read_pem(private_key)?;
        let mut keys = PrivateKeyDer::pem_slice_iter(&key_bytes);
        let key = keys
            .next()
            .and_then(|key| key.ok())
            .ok_or_else(|| err("CONTROL_TLS_CLIENT_IDENTITY_INVALID"))?;
        if keys.next().is_some() || chain.is_empty() {
            return Err(err("CONTROL_TLS_CLIENT_IDENTITY_INVALID"));
        }
        let mut config =
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()
                .map_err(|_| err("CONTROL_TLS_CLIENT_IDENTITY_INVALID"))?
                .with_root_certificates(roots)
                .with_client_auth_cert(chain, key)
                .map_err(|_| err("CONTROL_TLS_CLIENT_IDENTITY_INVALID"))?;
        // Each new connection must prove that the server requested a client
        // certificate. Resumed sessions may omit that handshake step.
        config.resumption = Resumption::disabled();
        Ok(Self(Arc::new(config)))
    }
}

fn read_pem(path: &Path) -> Result<Vec<u8>> {
    let invalid = || err("CONTROL_TLS_FILE_INVALID");
    let metadata = fs::metadata(path).map_err(|_| invalid())?;
    if !metadata.is_file() || metadata.len() > MAX_TLS_FILE_BYTES as u64 {
        return Err(invalid());
    }
    let file = File::open(path).map_err(|_| invalid())?;
    if !file.metadata().map_err(|_| invalid())?.is_file() {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    file.take(MAX_TLS_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| invalid())?;
    if bytes.is_empty() || bytes.len() > MAX_TLS_FILE_BYTES {
        return Err(invalid());
    }
    Ok(bytes)
}

pub(super) struct ClientTls {
    name: ServerName<'static>,
    config: Arc<ClientConfig>,
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> MakeTlsConnect<S> for VerifiedTls {
    type Stream = PostgresTlsStream<S>;
    type TlsConnect = ClientTls;
    type Error = io::Error;

    fn make_tls_connect(&mut self, host: &str) -> io::Result<Self::TlsConnect> {
        let name = ServerName::try_from(host.to_owned())
            .map_err(|_| io::Error::other("invalid PostgreSQL TLS hostname"))?;
        Ok(ClientTls {
            name,
            config: Arc::clone(&self.0),
        })
    }
}

#[derive(Debug)]
struct ClientCertificateRequest {
    resolver: Arc<dyn ResolvesClientCert>,
    selected: Arc<AtomicBool>,
}

impl ResolvesClientCert for ClientCertificateRequest {
    fn resolve(
        &self,
        root_hint_subjects: &[&[u8]],
        sigschemes: &[SignatureScheme],
    ) -> Option<Arc<CertifiedKey>> {
        let cert = self.resolver.resolve(root_hint_subjects, sigschemes);
        self.selected.store(cert.is_some(), Ordering::Relaxed);
        cert
    }

    fn has_certs(&self) -> bool {
        self.resolver.has_certs()
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> TlsConnect<S> for ClientTls {
    type Stream = PostgresTlsStream<S>;
    type Error = io::Error;
    type Future = Pin<Box<dyn Future<Output = io::Result<Self::Stream>> + Send>>;

    fn connect(self, stream: S) -> Self::Future {
        Box::pin(async move {
            let mut config = (*self.config).clone();
            let selected = Arc::new(AtomicBool::new(false));
            config.client_auth_cert_resolver = Arc::new(ClientCertificateRequest {
                resolver: Arc::clone(&config.client_auth_cert_resolver),
                selected: Arc::clone(&selected),
            });
            let stream = TlsConnector::from(Arc::new(config))
                .connect(self.name, stream)
                .await?;
            if !selected.load(Ordering::Relaxed) {
                return Err(io::Error::other(
                    "PostgreSQL server did not request client authentication",
                ));
            }
            Ok(PostgresTlsStream(stream))
        })
    }
}

pub(super) struct PostgresTlsStream<S>(client::TlsStream<S>);

impl<S: AsyncRead + AsyncWrite + Unpin> TlsStream for PostgresTlsStream<S> {
    fn channel_binding(&self) -> ChannelBinding {
        ChannelBinding::none()
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for PostgresTlsStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for PostgresTlsStream<S> {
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

    const DEV_DSN: &str = "postgresql://owner@localhost:5432/xone?sslmode=disable";
    const SECURE_DSN: &str = "postgresql://owner@pg.example:5432/xone?sslmode=verify-full";

    fn rejection(dsn: &str, allow_plaintext: bool, secret_dir: &Path) -> String {
        match ConnectionConfig::parse(dsn, allow_plaintext, secret_dir) {
            Ok(_) => panic!("invalid PostgreSQL profile was accepted"),
            Err(error) => error.0,
        }
    }

    #[test]
    fn plaintext_requires_an_explicit_development_profile() {
        let directory = Path::new(".");
        let dev = ConnectionConfig::parse(DEV_DSN, true, directory).unwrap();
        assert!(dev.tls.is_none());
        assert_eq!(dev.postgres.get_ssl_mode(), SslMode::Disable);
        assert_eq!(dev.postgres.get_target_session_attrs(), TargetSessionAttrs::ReadWrite);
        assert_eq!(
            rejection(DEV_DSN, false, directory),
            "CONTROL_EXPLICIT_DEVELOPMENT_DSN_REQUIRED"
        );
        for mode in ["prefer", "require"] {
            let dsn = DEV_DSN.replace("disable", mode);
            assert_eq!(
                rejection(&dsn, false, directory),
                "CONTROL_TLS_VERIFY_FULL_REQUIRED"
            );
            assert_eq!(
                rejection(&dsn, true, directory),
                "CONTROL_EXPLICIT_DEVELOPMENT_DSN_REQUIRED"
            );
        }
        assert_eq!(
            rejection(SECURE_DSN, true, directory),
            "CONTROL_EXPLICIT_DEVELOPMENT_DSN_REQUIRED"
        );
    }

    #[test]
    fn secure_tls_requires_explicit_unambiguous_parameters_and_redacts_files() {
        let directory = Path::new("an-unavailable-private-directory");
        assert_eq!(
            rejection(SECURE_DSN, false, directory),
            "CONTROL_TLS_FILES_REQUIRED"
        );
        for parameter in ["sslmode=disable", "ssl%6dode=disable", "hostaddr=127.0.0.1"] {
            let dsn = format!("{SECURE_DSN}&{parameter}");
            assert_eq!(
                rejection(&dsn, false, directory),
                "CONTROL_DSN_UNSUPPORTED_PARAMETER"
            );
        }
        let missing = format!(
            "{SECURE_DSN}&sslrootcert=private-ca.pem&sslcert=private-client.pem&sslkey=private-client.key"
        );
        assert_eq!(
            rejection(&missing, false, directory),
            "CONTROL_TLS_FILE_INVALID"
        );
    }
}
