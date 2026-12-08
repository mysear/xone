use rustls::{
    pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer},
    server::WebPkiClientVerifier,
    ClientConfig, RootCertStore, ServerConfig,
};
use serde::{Deserialize, Serialize};
use std::{fs, io::Read, path::Path, sync::Arc};
use xone_domain::{err, Result};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TlsFiles {
    pub ca_file: String,
    pub cert_file: String,
    pub key_file: String,
}

impl TlsFiles {
    fn roots(&self, root: &Path) -> Result<RootCertStore> {
        let mut roots = RootCertStore::empty();
        for cert in CertificateDer::pem_slice_iter(&read_pem(&root.join(&self.ca_file))?) {
            roots
                .add(cert.map_err(|_| err("STATE_TLS_CA_INVALID"))?)
                .map_err(|_| err("STATE_TLS_CA_INVALID"))?;
        }
        if roots.is_empty() {
            return Err(err("STATE_TLS_CA_INVALID"));
        }
        Ok(roots)
    }

    fn identity(
        &self,
        root: &Path,
    ) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
        let invalid = || err("STATE_TLS_IDENTITY_INVALID");
        let chain = CertificateDer::pem_slice_iter(&read_pem(&root.join(&self.cert_file))?)
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|_| invalid())?;
        let pem = read_pem(&root.join(&self.key_file))?;
        let mut keys = PrivateKeyDer::pem_slice_iter(&pem);
        let key = keys.next().ok_or_else(invalid)?.map_err(|_| invalid())?;
        if chain.is_empty() || keys.next().is_some() {
            return Err(invalid());
        }
        Ok((chain, key))
    }

    pub fn server_config(&self, root: &Path) -> Result<ServerConfig> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let clients = WebPkiClientVerifier::builder_with_provider(
            Arc::new(self.roots(root)?),
            Arc::clone(&provider),
        )
        .build()
        .map_err(|_| err("STATE_TLS_CA_INVALID"))?;
        let (chain, key) = self.identity(root)?;
        ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|_| err("STATE_TLS_CONFIG_INVALID"))?
            .with_client_cert_verifier(clients)
            .with_single_cert(chain, key)
            .map_err(|_| err("STATE_TLS_IDENTITY_INVALID"))
    }

    pub fn client_config(&self, root: &Path) -> Result<ClientConfig> {
        let roots = self.roots(root)?;
        let (chain, key) = self.identity(root)?;
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|_| err("STATE_TLS_CONFIG_INVALID"))?
            .with_root_certificates(roots)
            .with_client_auth_cert(chain, key)
            .map_err(|_| err("STATE_TLS_IDENTITY_INVALID"))
    }

    pub fn grpc_client_config(&self, root: &Path) -> Result<tonic::transport::ClientTlsConfig> {
        use tonic::transport::{Certificate, ClientTlsConfig, Identity};
        let ca = read_pem(&root.join(&self.ca_file))?;
        let cert = read_pem(&root.join(&self.cert_file))?;
        let key = read_pem(&root.join(&self.key_file))?;
        Ok(ClientTlsConfig::new()
            .ca_certificate(Certificate::from_pem(ca))
            .identity(Identity::from_pem(cert, key)))
    }
}

fn read_pem(path: &Path) -> Result<Vec<u8>> {
    const MAX_PEM: u64 = 1 << 20;
    let invalid = || err("STATE_TLS_FILE_INVALID");
    let meta = fs::metadata(path).map_err(|_| invalid())?;
    if !meta.is_file() || meta.len() > MAX_PEM {
        return Err(invalid());
    }
    let file = fs::File::open(path).map_err(|_| invalid())?;
    if !file.metadata().map_err(|_| invalid())?.is_file() {
        return Err(invalid());
    }
    let mut pem = Vec::new();
    file.take(MAX_PEM + 1)
        .read_to_end(&mut pem)
        .map_err(|_| invalid())?;
    if pem.is_empty() || pem.len() as u64 > MAX_PEM {
        return Err(invalid());
    }
    Ok(pem)
}
