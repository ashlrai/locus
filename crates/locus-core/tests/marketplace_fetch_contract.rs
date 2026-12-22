//! Behavior contracts for the network half of `locus_core::marketplace`, the
//! path `locus adapter search` / `locus adapter install` take. Everything is
//! served from an exact-loopback HTTP fixture, so no test leaves the host.
//!
//! Pinned contracts:
//! - `search_indexes` matches case-insensitively over id, name, description
//!   and publisher. An index that is unreachable, non-2xx, not JSON or not
//!   schema `version = 1` becomes a warning naming the source, never a fatal
//!   error and never an echo of the (possibly signed) URL.
//! - `fetch_url` accepts a body up to 1 MiB and refuses anything larger.
//! - `fetch_manifest` refuses a manifest whose id differs from its index
//!   entry, and an index entry that advertises a tool the manifest lacks.

use locus_core::adapter_registry::AdapterManifestEntry;
use locus_core::binding::UpstreamSpec;
use locus_core::marketplace::{
    fetch_index, fetch_manifest, fetch_url, search_indexes, CommunityAdapterManifest,
    CommunityIndexEntry, IndexSource, COMMUNITY_MANIFEST_VERSION,
};
use serde_json::json;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpListener;

const MIB: usize = 1024 * 1024;

/// Serve `routes` (path → status, body) on 127.0.0.1 until the test process
/// exits; unknown paths answer 404. Returns `http://127.0.0.1:<port>`.
fn serve(routes: Vec<(&str, u16, String)>) -> String {
    let routes: BTreeMap<String, (u16, String)> = routes
        .into_iter()
        .map(|(path, status, body)| (path.to_string(), (status, body)))
        .collect();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut request = Vec::new();
            let mut buf = [0u8; 1024];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => request.extend_from_slice(&buf[..n]),
                }
            }
            let line = String::from_utf8_lossy(&request);
            let target = line.split_whitespace().nth(1).unwrap_or("/");
            let path = target.split('?').next().unwrap_or(target);
            let (status, body) = routes
                .get(path)
                .cloned()
                .unwrap_or((404, "not found".into()));
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(body.as_bytes());
        }
    });
    base
}

/// A loopback URL nothing listens on (bound, then released).
fn dead_url() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    format!("http://{addr}/index.json")
}

fn entry_json(id: &str, name: &str, description: &str, publisher: &str) -> serde_json::Value {
    json!({
        "id": id,
        "name": name,
        "description": description,
        "publisher": publisher,
        "version": "1.0.0",
        "manifest_url": format!("https://example.invalid/{id}.json"),
        "tools": [format!("{id}.read")],
    })
}

fn index_body(version: u32, adapters: Vec<serde_json::Value>) -> String {
    json!({ "version": version, "name": "fixture", "adapters": adapters }).to_string()
}

fn manifest(id: &str, tools: &[&str]) -> CommunityAdapterManifest {
    CommunityAdapterManifest {
        manifest_version: COMMUNITY_MANIFEST_VERSION,
        entry: AdapterManifestEntry {
            id: id.into(),
            name: format!("{id} adapter"),
            status: "community".into(),
            synthetic: false,
            capabilities: vec![],
            frozen_selectors: vec![],
            tools: tools.iter().map(|t| t.to_string()).collect(),
            destructive_tools: vec![],
            description: format!("Community adapter for {id}"),
            signature: None,
            signed_by: Some("test-publisher".into()),
        },
        upstream: Some(UpstreamSpec::new("npx").with_args(vec!["-y".into(), format!("mcp-{id}")])),
        credential_env: Some(format!("{}_API_KEY", id.to_ascii_uppercase())),
        publisher: "Test Publisher".into(),
        version: "1.0.0".into(),
    }
}

fn index_entry(id: &str, manifest_url: String, tools: &[&str]) -> CommunityIndexEntry {
    CommunityIndexEntry {
        id: id.into(),
        name: format!("{id} adapter"),
        description: String::new(),
        publisher: "Test Publisher".into(),
        version: "1.0.0".into(),
        manifest_url,
        tools: tools.iter().map(|t| t.to_string()).collect(),
        capabilities: vec![],
    }
}

#[test]
fn search_matches_every_text_field_case_insensitively() {
    let base = serve(vec![(
        "/index.json",
        200,
        index_body(
            1,
            vec![
                entry_json("linear", "Linear", "Issue tracker", "Acme Labs"),
                entry_json("notion", "Notion", "Docs; syncs with LINEAR", "Acme Labs"),
                entry_json("crm", "CRM", "Customer records", "Linear Partners"),
                entry_json("billing", "Billing", "Invoices", "Other Co"),
            ],
        ),
    )]);
    let sources = vec![IndexSource {
        name: "main".into(),
        url: format!("{base}/index.json"),
    }];

    let ids = |query: &str| {
        let (hits, warnings) = search_indexes(&sources, query);
        assert!(warnings.is_empty(), "{warnings:?}");
        hits.into_iter().map(|e| e.id).collect::<Vec<_>>()
    };
    // id/name, description and publisher all match, in index order.
    assert_eq!(ids("LiNeAr"), ["linear", "notion", "crm"]);
    assert_eq!(ids("invoices"), ["billing"]);
    assert!(ids("no-such-adapter").is_empty());
    // An empty query lists the whole index.
    assert_eq!(ids(""), ["linear", "notion", "crm", "billing"]);
}

#[test]
fn search_survives_bad_indexes_as_warnings_without_echoing_urls() {
    let good = serve(vec![
        (
            "/index.json",
            200,
            index_body(1, vec![entry_json("linear", "Linear", "", "Acme")]),
        ),
        (
            "/v2.json",
            200,
            index_body(2, vec![entry_json("future", "Future", "", "Acme")]),
        ),
        ("/garbage.json", 200, "<html>not an index</html>".into()),
        ("/error.json", 500, "{}".into()),
    ]);
    let secret = "sig=fixture-signed-query";
    let sources = vec![
        IndexSource {
            name: "offline".into(),
            url: format!("{}?{secret}", dead_url()),
        },
        IndexSource {
            name: "main".into(),
            url: format!("{good}/index.json"),
        },
        IndexSource {
            name: "newer".into(),
            url: format!("{good}/v2.json?{secret}"),
        },
        IndexSource {
            name: "garbage".into(),
            url: format!("{good}/garbage.json?{secret}"),
        },
        IndexSource {
            name: "broken".into(),
            url: format!("{good}/error.json?{secret}"),
        },
    ];

    let (hits, warnings) = search_indexes(&sources, "");
    // The healthy index still answers; a v2 index's entries are not trusted.
    let ids: Vec<_> = hits.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(ids, ["linear"]);
    assert_eq!(warnings.len(), 4, "{warnings:?}");
    for (warning, name) in warnings
        .iter()
        .zip(["offline", "newer", "garbage", "broken"])
    {
        assert!(
            warning.starts_with(&format!("index `{name}` unreachable: ")),
            "{warning}"
        );
        assert!(!warning.contains(secret), "URL query leaked: {warning}");
        assert!(!warning.contains("127.0.0.1"), "URL leaked: {warning}");
    }
    assert!(
        warnings[1].contains("unsupported community index schema"),
        "{}",
        warnings[1]
    );
    assert!(
        warnings[2].contains("not a Locus community index"),
        "{}",
        warnings[2]
    );
    assert!(warnings[3].contains("non-success"), "{}", warnings[3]);
    // The same failures are hard errors for a direct fetch.
    assert!(fetch_index(&sources[2].url).is_err());
    assert!(fetch_index(&sources[1].url).is_ok());
}

#[test]
fn fetch_accepts_one_mebibyte_and_refuses_one_byte_more() {
    let base = serve(vec![
        ("/max", 200, "a".repeat(MIB)),
        ("/over", 200, "a".repeat(MIB + 1)),
    ]);
    assert_eq!(fetch_url(&format!("{base}/max")).unwrap().len(), MIB);
    let err = fetch_url(&format!("{base}/over")).unwrap_err().to_string();
    assert!(err.contains("exceeds 1 MiB"), "{err}");
}

#[test]
fn fetch_manifest_binds_the_index_entry_to_the_manifest() {
    let linear =
        serde_json::to_string(&manifest("linear", &["linear.read", "linear.write"])).unwrap();
    let base = serve(vec![("/linear.json", 200, linear)]);
    let url = format!("{base}/linear.json");

    // A subset of the manifest's tools is fine; the manifest comes back as signed.
    let got = fetch_manifest(&index_entry("linear", url.clone(), &["linear.read"])).unwrap();
    assert_eq!(got.entry.id, "linear");
    assert_eq!(got.entry.tools, ["linear.read", "linear.write"]);

    // The index cannot relabel a manifest as a different adapter...
    let err = fetch_manifest(&index_entry("notion", url.clone(), &[]))
        .unwrap_err()
        .to_string();
    assert!(err.contains("manifest id mismatch"), "{err}");

    // ...or advertise a tool the signed manifest never declared.
    let err = fetch_manifest(&index_entry(
        "linear",
        url,
        &["linear.read", "linear.admin"],
    ))
    .unwrap_err()
    .to_string();
    assert!(err.contains("declares tool `linear.admin`"), "{err}");

    // A plain-HTTP non-loopback manifest URL is refused before any fetch.
    let err = fetch_manifest(&index_entry(
        "linear",
        "http://example.invalid/linear.json".into(),
        &[],
    ))
    .unwrap_err()
    .to_string();
    assert!(err.contains("HTTPS or exact loopback HTTP"), "{err}");
}
