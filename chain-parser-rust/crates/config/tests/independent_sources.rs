use serde::Deserialize;
use xone_config::{
    validate_rpc_source_set, validate_yellowstone_source_set, RpcSourceIdentity,
    YellowstoneSourceConfig,
};

#[derive(Deserialize)]
struct Case {
    rpc_urls: Vec<String>,
    rpc_sources: Option<Vec<RpcSourceIdentity>>,
    #[serde(rename = "yellowstone")]
    _yellowstone: serde_json::Value,
    require_independent_sources: bool,
    expected_error: Option<String>,
    go_supported: bool,
}

#[derive(Deserialize)]
struct YellowstoneCase {
    sources: Vec<YellowstoneIdentityCase>,
    require: bool,
    expected_error: Option<String>,
}

#[derive(Deserialize)]
struct YellowstoneIdentityCase {
    endpoint: String,
    provider: Option<String>,
    failure_domain: Option<String>,
}

#[test]
fn shared_independent_source_vectors_match() {
    let cases: Vec<Case> = serde_json::from_str(include_str!("independent-sources.json")).unwrap();
    assert!(cases.len() >= 30);
    for case in cases {
        if !case.go_supported {
            continue;
        }
        let result = validate_rpc_source_set(
            &case.rpc_urls,
            case.rpc_sources.as_deref(),
            case.require_independent_sources,
        );
        match case.expected_error {
            Some(expected) => assert_eq!(result.unwrap_err().0, expected),
            None => result.unwrap(),
        }
    }
}

#[test]
fn independent_source_pair_enumeration_reference() {
    let cases: Vec<Case> = serde_json::from_str(include_str!("independent-sources.json")).unwrap();
    for case in cases.into_iter().filter(|c| {
        c.require_independent_sources && c.expected_error.is_none() && c.rpc_sources.is_some()
    }) {
        let sources = case.rpc_sources.unwrap();
        let expected = sources.iter().enumerate().any(|(i, a)| {
            sources[i + 1..]
                .iter()
                .any(|b| a.provider != b.provider && a.failure_domain != b.failure_domain)
        });
        assert!(expected);
    }
}

#[test]
fn independent_sources_fixed_seed_random_2000() {
    let mut seed = 0x9e3779b97f4a7c15u64;
    let mut next = || {
        seed ^= seed << 7;
        seed ^= seed >> 9;
        seed
    };
    for _ in 0..2000 {
        let count = (next() % 6 + 1) as usize;
        let urls = (0..count)
            .map(|i| format!("https://random-{}.example", (b'a' + i as u8) as char))
            .collect::<Vec<_>>();
        let sources = (0..count)
            .map(|_| RpcSourceIdentity {
                provider: ((b'a' + (next() % 3) as u8) as char).to_string(),
                failure_domain: ((b'x' + (next() % 3) as u8) as char).to_string(),
            })
            .collect::<Vec<_>>();
        let expected = sources.iter().enumerate().any(|(i, a)| {
            sources[i + 1..]
                .iter()
                .any(|b| a.provider != b.provider && a.failure_domain != b.failure_domain)
        });
        assert_eq!(
            validate_rpc_source_set(&urls, Some(&sources), true).is_ok(),
            expected
        );
        let mut reversed_urls = urls.clone();
        let mut reversed_sources = sources.clone();
        reversed_urls.reverse();
        reversed_sources.reverse();
        assert_eq!(
            validate_rpc_source_set(&reversed_urls, Some(&reversed_sources), true).is_ok(),
            expected
        );
        let mut reversed_urls = urls.clone();
        let mut reversed_sources = sources.clone();
        reversed_urls.reverse();
        reversed_sources.reverse();
        assert_eq!(
            validate_rpc_source_set(&reversed_urls, Some(&reversed_sources), true).is_ok(),
            expected
        );
    }
}

#[test]
fn independent_sources_url_edges_and_errors_do_not_leak() {
    let cases = [
        (
            vec![
                "https://same.example".into(),
                "https://same.example:8545".into(),
            ],
            vec![
                RpcSourceIdentity {
                    provider: "a".into(),
                    failure_domain: "x".into(),
                },
                RpcSourceIdentity {
                    provider: "a".into(),
                    failure_domain: "y".into(),
                },
            ],
        ),
        (
            vec![
                "https://[2001:db8::1]:443".into(),
                "https://[2001:db8::2]:443".into(),
            ],
            vec![
                RpcSourceIdentity {
                    provider: "a".into(),
                    failure_domain: "x".into(),
                },
                RpcSourceIdentity {
                    provider: "b".into(),
                    failure_domain: "y".into(),
                },
            ],
        ),
        (
            vec![
                "https://user:secret@a.example/path?token=secret".into(),
                "https://b.example/path?x=1".into(),
            ],
            vec![
                RpcSourceIdentity {
                    provider: "a".into(),
                    failure_domain: "x".into(),
                },
                RpcSourceIdentity {
                    provider: "b".into(),
                    failure_domain: "y".into(),
                },
            ],
        ),
        (
            vec!["https://%zz".into(), "https://b.example".into()],
            vec![
                RpcSourceIdentity {
                    provider: "a".into(),
                    failure_domain: "x".into(),
                },
                RpcSourceIdentity {
                    provider: "b".into(),
                    failure_domain: "y".into(),
                },
            ],
        ),
    ];
    for (urls, sources) in cases {
        let result = validate_rpc_source_set(&urls, Some(&sources), true);
        if urls[0].contains("%zz") {
            assert_eq!(result.unwrap_err().0, "INDEPENDENT_SOURCES_REQUIRED");
        }
    }
    let url = "https://user:secret@bad host.example/path?token=secret";
    let error = validate_rpc_source_set(
        &[url.into(), "https://b.example".into()],
        Some(&[
            RpcSourceIdentity {
                provider: "a".into(),
                failure_domain: "x".into(),
            },
            RpcSourceIdentity {
                provider: "b".into(),
                failure_domain: "y".into(),
            },
        ]),
        true,
    )
    .unwrap_err();
    assert!(!error.0.contains("secret") && !error.0.contains(url));
}

#[test]
fn independent_sources_do_not_leak_urls() {
    let url = "https://user:secret@bad host.example/path?token=secret";
    let error = validate_rpc_source_set(
        &[url.into(), "https://b.example".into()],
        Some(&[
            RpcSourceIdentity {
                provider: "a".into(),
                failure_domain: "x".into(),
            },
            RpcSourceIdentity {
                provider: "b".into(),
                failure_domain: "y".into(),
            },
        ]),
        true,
    )
    .unwrap_err()
    .0;
    assert!(!error.contains("secret"));
    assert!(!error.contains(url));
}

#[test]
fn independent_sources_both_dimensions_and_host_guards() {
    let same_domain = vec![
        RpcSourceIdentity {
            provider: "a".into(),
            failure_domain: "x".into(),
        },
        RpcSourceIdentity {
            provider: "b".into(),
            failure_domain: "x".into(),
        },
    ];
    assert_eq!(
        validate_rpc_source_set(
            &["https://a.example".into(), "https://b.example".into()],
            Some(&same_domain),
            true
        )
        .unwrap_err()
        .0,
        "INDEPENDENT_SOURCES_REQUIRED"
    );
    let same_host = vec![
        RpcSourceIdentity {
            provider: "a".into(),
            failure_domain: "x".into(),
        },
        RpcSourceIdentity {
            provider: "b".into(),
            failure_domain: "y".into(),
        },
    ];
    assert_eq!(
        validate_rpc_source_set(
            &["https://a.example".into(), "https://A.EXAMPLE.:2".into()],
            Some(&same_host),
            true
        )
        .unwrap_err()
        .0,
        "INDEPENDENT_SOURCES_REQUIRED"
    );
}

#[test]
fn shared_yellowstone_source_vectors_match() {
    let cases: Vec<Case> = serde_json::from_str(include_str!("independent-sources.json")).unwrap();
    for case in cases {
        let raw = case._yellowstone;
        if raw.is_null() {
            continue;
        }
        let yellowstone: YellowstoneCase = serde_json::from_value(raw).unwrap();
        let sources = yellowstone
            .sources
            .into_iter()
            .map(|source| YellowstoneSourceConfig {
                endpoint: source.endpoint,
                source_id: "id".into(),
                token_file: None,
                allow_loopback_plaintext: true,
                manifest_directory: "manifest".into(),
                provider: source.provider,
                failure_domain: source.failure_domain,
            })
            .collect::<Vec<_>>();
        let result = validate_yellowstone_source_set(&sources, yellowstone.require);
        match yellowstone.expected_error {
            Some(expected) => assert_eq!(result.unwrap_err().0, expected),
            None => result.unwrap(),
        }
    }
}
