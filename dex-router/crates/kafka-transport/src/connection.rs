use openssl::{pkey::PKey, x509::X509};
use rdkafka::ClientConfig;
use std::{
    fs::{self, File},
    io::Read,
    path::Path,
};
use xone_domain::{err, Result};

pub struct BrokerConnection(ClientConfig);

impl BrokerConnection {
    pub fn plaintext(brokers: &[String]) -> Self {
        let mut client = ClientConfig::new();
        client.set("bootstrap.servers", brokers.join(","));
        client.set("security.protocol", "plaintext");
        Self(client)
    }

    pub fn mutual_tls(brokers: &[String], ca: &Path, cert: &Path, key: &Path) -> Result<Self> {
        let ca = read_pem(ca)?;
        let cert = read_pem(cert)?;
        let key = read_pem(key)?;
        let invalid = || err("KAFKA_TLS_MATERIAL_INVALID");
        let roots = X509::stack_from_pem(ca.as_bytes()).map_err(|_| invalid())?;
        let chain = X509::stack_from_pem(cert.as_bytes()).map_err(|_| invalid())?;
        let leaf = chain.first().ok_or_else(invalid)?;
        let public_key = leaf.public_key().map_err(|_| invalid())?;
        // Supply an explicit passphrase to the parser so it cannot prompt.
        if key.lines().any(|line| {
            line == "-----BEGIN ENCRYPTED PRIVATE KEY-----" || line.starts_with("Proc-Type:")
        }) {
            return Err(invalid());
        }
        let private_key =
            PKey::private_key_from_pem_passphrase(key.as_bytes(), b"").map_err(|_| invalid())?;
        if roots.is_empty() || !public_key.public_eq(&private_key) {
            return Err(invalid());
        }

        let mut client = ClientConfig::new();
        client
            .set("bootstrap.servers", brokers.join(","))
            .set("security.protocol", "ssl")
            .set("enable.ssl.certificate.verification", "true")
            .set("ssl.endpoint.identification.algorithm", "https")
            .set("ssl.ca.pem", ca)
            .set("ssl.certificate.pem", cert)
            .set("ssl.key.pem", key);
        Ok(Self(client))
    }

    pub(crate) fn client_config(&self) -> ClientConfig {
        self.0.clone()
    }

    pub(crate) fn requires_topic_id(&self) -> bool {
        self.0.get("security.protocol") != Some("plaintext")
    }
}

fn read_pem(path: &Path) -> Result<String> {
    const LIMIT: u64 = 1 << 20;
    let unreadable = || err("KAFKA_TLS_FILE_UNREADABLE");
    if !fs::metadata(path).map_err(|_| unreadable())?.is_file() {
        return Err(unreadable());
    }
    let file = File::open(path).map_err(|_| unreadable())?;
    let meta = file.metadata().map_err(|_| unreadable())?;
    if !meta.is_file() || meta.len() > LIMIT {
        return Err(unreadable());
    }
    let mut pem = String::new();
    file.take(LIMIT + 1)
        .read_to_string(&mut pem)
        .map_err(|_| unreadable())?;
    if pem.is_empty() || pem.len() as u64 > LIMIT || pem.contains('\0') {
        return Err(err("KAFKA_TLS_MATERIAL_INVALID"));
    }
    Ok(pem)
}
