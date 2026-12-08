use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path};
use xone_domain::{err, Result};
use xone_kafka_transport::BrokerConnection;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Kafka {
    pub brokers: Vec<String>,
    pub topics: BTreeMap<String, String>,
    pub replica_id: String,
    pub chunk_bytes: usize,
    pub transaction_timeout_ms: u64,
    pub max_tail_records: usize,
    pub security_protocol: String,
    pub allow_plaintext_development: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tls_ca_file: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tls_cert_file: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tls_key_file: String,
}

impl Kafka {
    pub(crate) fn valid_security_profile(&self) -> bool {
        let files = [&self.tls_ca_file, &self.tls_cert_file, &self.tls_key_file];
        match self.security_protocol.as_str() {
            "PLAINTEXT" => self.allow_plaintext_development && files.iter().all(|p| p.is_empty()),
            "SSL" => {
                !self.allow_plaintext_development && files.iter().all(|p| !p.trim().is_empty())
            }
            _ => false,
        }
    }

    pub fn connection(&self, root: &Path) -> Result<BrokerConnection> {
        if !self.valid_security_profile() {
            return Err(err("CONFIG_CONSTRAINT_VIOLATION"));
        }
        if self.security_protocol == "PLAINTEXT" {
            return Ok(BrokerConnection::plaintext(&self.brokers));
        }
        BrokerConnection::mutual_tls(
            &self.brokers,
            &root.join(&self.tls_ca_file),
            &root.join(&self.tls_cert_file),
            &root.join(&self.tls_key_file),
        )
    }
}
