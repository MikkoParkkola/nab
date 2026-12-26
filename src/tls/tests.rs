// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Tests for nab's TLS trust policy against the eMudhra compromise.
//!
//! Fixtures in tests/fixtures/emudhra/ are the public chains and roots
//! published at <https://emudhra.we-have-a-problem.com> (chains.zip, roots.json).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, RootCertStore, SignatureScheme};

use super::*;

/// 2026-11-15T00:00:00Z, inside every published leaf's validity window.
const AT: u64 = 1_794_700_800;

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/emudhra")
}

fn pem_certs(path: &Path) -> Vec<CertificateDer<'static>> {
    CertificateDer::pem_file_iter(path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        .map(Result::unwrap)
        .collect()
}

/// ECC Root CA - G3 and AAA Certificate Services: the roots macOS and Spark
/// still trust, through which every published chain validates.
fn trusted_issuer_roots() -> Vec<CertificateDer<'static>> {
    pem_certs(&fixtures().join("roots.pem"))
}

/// All four roots that issued or cross-signed the compromised intermediates.
fn all_issuer_roots() -> Vec<CertificateDer<'static>> {
    let mut roots = trusted_issuer_roots();
    roots.extend(pem_certs(&fixtures().join("issuing-roots.pem")));
    roots
}

/// The 16 published chains (14 served, 2 key-rollover), leaf first, with the
/// hostname each leaf certifies.
fn published_chains() -> Vec<(String, Vec<CertificateDer<'static>>)> {
    let mut paths: Vec<_> = std::fs::read_dir(fixtures().join("chains"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "pem"))
        .collect();
    paths.sort();
    assert_eq!(paths.len(), 16, "fixture set changed");
    paths
        .iter()
        .map(|p| {
            let host = p.file_stem().unwrap().to_str().unwrap().to_owned();
            (host, pem_certs(p))
        })
        .collect()
}

fn store(roots: &[CertificateDer<'static>]) -> RootCertStore {
    let mut store = RootCertStore::empty();
    for root in roots {
        store.add(root.clone()).unwrap();
    }
    store
}

fn at() -> UnixTime {
    UnixTime::since_unix_epoch(Duration::from_secs(AT))
}

fn name(host: &str) -> ServerName<'static> {
    ServerName::try_from(host.to_owned()).unwrap()
}

fn is_distrusted(err: &rustls::Error) -> bool {
    matches!(err, rustls::Error::InvalidCertificate(CertificateError::Other(other))
        if format!("{:?}", other.0).contains("CertDistrusted"))
}

/// `BoringSSL` verification, the library the impersonation client links.
/// It has no distrust list, so it is the positive control: it shows a
/// fixture's chain, hostname and time are otherwise acceptable.
fn boringssl_verify(
    anchors: &[CertificateDer<'_>],
    chain: &[CertificateDer<'_>],
    host: &str,
) -> Result<(), i32> {
    use btls::stack::Stack;
    use btls::x509::store::X509StoreBuilder;
    use btls::x509::verify::X509VerifyParam;
    use btls::x509::{X509, X509StoreContext};

    // Built like wreq's CertStore::from_der_certs: add_cert per DER, no flags.
    let mut builder = X509StoreBuilder::new().unwrap();
    for anchor in anchors {
        builder.add_cert(X509::from_der(anchor).unwrap()).unwrap();
    }
    let mut param = X509VerifyParam::new().unwrap();
    param.set_time(AT.try_into().unwrap());
    param.set_host(host).unwrap();
    builder.set_param(&param).unwrap();
    let store = builder.build();

    let leaf = X509::from_der(&chain[0]).unwrap();
    let mut rest = Stack::new().unwrap();
    for cert in &chain[1..] {
        rest.push(X509::from_der(cert).unwrap()).unwrap();
    }
    let mut ctx = X509StoreContext::new().unwrap();
    ctx.init(&store, &leaf, &rest, |c| {
        Ok(if c.verify_cert()? {
            Ok(())
        } else {
            Err(c.verify_result().err().map_or(0, |e| e.as_raw()))
        })
    })
    .unwrap()
}

/// An OS verifier stand-in with a fixed answer.
#[derive(Debug)]
struct FixedOs(bool);

impl ServerCertVerifier for FixedOs {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if self.0 {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::InvalidCertificate(
                CertificateError::UnknownIssuer,
            ))
        }
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        unreachable!()
    }
    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        unreachable!()
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        Vec::new()
    }
}

fn enforced(roots: &[CertificateDer<'static>], os_accepts: bool) -> EnforcedVerifier {
    EnforcedVerifier::new(
        store(roots),
        Arc::new(FixedOs(os_accepts)),
        NativeChainCheck::Disabled,
    )
    .unwrap()
}

/// Upper-case hex of impacted-intermediates.json `spki_sha256` for
/// "EM DV TLS CA - G3B". Filled from the advisory by a separate session.
const DV_G3B_SPKI_HEX: &str = "EBED6475C2C2D80FCB199F3FE8DD6E6B3CE60B77EB15D4E42C3DEC0C6F5B5105";

/// Upper-case hex of roots.json `spki_sha256` for "emSign ECC Root CA - G3".
/// Filled from the advisory by a separate session.
const ECC_G3_ROOT_SPKI_HEX: &str =
    "8D417DB2DD8BF5E3084D1E3F196D583849D81BDD4C00C70B9D39369E96B8C782";

fn upper_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02X}");
        out
    })
}

// ── Positive control: every fixture is otherwise valid ──────────────────────

#[test]
fn boringssl_accepts_every_published_chain_with_the_issuer_roots() {
    let roots = trusted_issuer_roots();
    for (host, chain) in published_chains() {
        assert_eq!(boringssl_verify(&roots, &chain, &host), Ok(()), "{host}");
    }
}

// ── Deny list ───────────────────────────────────────────────────────────────

#[test]
fn every_published_chain_carries_a_distrusted_spki() {
    for (host, chain) in published_chains() {
        assert!(
            has_distrusted_spki(chain.iter().map(AsRef::as_ref)),
            "{host}"
        );
        assert!(!has_distrusted_spki([chain[0].as_ref()]), "{host}: leaf");
    }
}

#[test]
fn deny_list_holds_eight_distinct_advisory_hashes() {
    assert_eq!(DV_G3B_SPKI_HEX.len(), 64, "placeholder not filled");
    let hex: Vec<String> = DISTRUSTED_SPKI_SHA256
        .iter()
        .map(|h| upper_hex(h))
        .collect();
    assert!(hex.iter().any(|h| h == DV_G3B_SPKI_HEX));
    let mut unique = hex;
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), 8);
}

/// Common name of an X.509 name, parsed by `BoringSSL` (nab itself has no
/// X.509 parser).
fn common_name(name: &btls::x509::X509NameRef) -> String {
    name.entries_by_nid(btls::nid::Nid::COMMONNAME)
        .next()
        .and_then(|entry| entry.data().as_utf8().ok())
        .map(|cn| cn.to_string())
        .unwrap_or_default()
}

/// Guards the hand-typed hash constants: the six TLS entries must equal the
/// SPKI hashes computed from the published intermediates, so a typo fails.
/// The two code-signing entries (the last two) cannot affect TLS and have no
/// fixture; they are covered only by the distinctness test above.
#[test]
fn tls_deny_list_entries_match_the_published_intermediates() {
    use std::collections::BTreeSet;

    let mut computed = BTreeSet::new();
    for (_, chain) in published_chains() {
        for der in &chain[1..] {
            let cert = btls::x509::X509::from_der(der).unwrap();
            let subject = common_name(cert.subject_name());
            let issuer = common_name(cert.issuer_name());
            // The intermediates proper: skips the self-issued key-rollover
            // certificates (subject == issuer) and anything that is not one.
            if subject.starts_with("EM ") && subject.contains(" TLS CA - G3") && subject != issuer {
                computed.insert(spki_sha256(der).unwrap());
            }
        }
    }
    assert_eq!(computed.len(), 6, "expected the six TLS intermediates");
    let pinned: BTreeSet<[u8; 32]> = DISTRUSTED_SPKI_SHA256[..6].iter().copied().collect();
    assert!(
        computed == pinned,
        "TLS entries of DISTRUSTED_SPKI_SHA256 do not match the published intermediates"
    );
}

/// The issuer list must equal the whole-certificate SHA-256 of the four
/// issuing roots in the fixtures.
#[test]
fn issuer_list_matches_the_issuing_root_fixtures() {
    use std::collections::BTreeSet;

    let computed: BTreeSet<[u8; 32]> = all_issuer_roots().iter().map(|c| sha256(c)).collect();
    assert_eq!(computed.len(), 4);
    let pinned: BTreeSet<[u8; 32]> = EMUDHRA_ISSUER_SHA256.iter().copied().collect();
    assert!(
        computed == pinned,
        "EMUDHRA_ISSUER_SHA256 does not match the issuing-root fixtures"
    );
}

#[test]
fn spki_hash_matches_the_advisory_for_a_root() {
    assert_eq!(ECC_G3_ROOT_SPKI_HEX.len(), 64, "placeholder not filled");
    let ecc_g3 = &trusted_issuer_roots()[0];
    assert_eq!(
        upper_hex(&spki_sha256(ecc_g3).unwrap()),
        ECC_G3_ROOT_SPKI_HEX
    );
}

// ── webpki half (Linux path; first gate everywhere) ─────────────────────────

#[test]
fn webpki_refuses_every_published_chain_as_distrusted() {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let verifier = WebPkiServerVerifier::builder_with_provider(
        Arc::new(store(&trusted_issuer_roots())),
        provider,
    )
    .build()
    .unwrap();
    for (host, chain) in published_chains() {
        let err = verifier
            .verify_server_cert(&chain[0], &chain[1..], &name(&host), &[], at())
            .expect_err(&host);
        assert!(is_distrusted(&err), "{host}: {err:?}");
    }
}

// ── EnforcedVerifier ────────────────────────────────────────────────────────

#[test]
fn enforced_refuses_published_chains_even_when_the_os_accepts() {
    let verifier = enforced(&trusted_issuer_roots(), true);
    for (host, chain) in published_chains() {
        let err = verifier
            .verify_server_cert(&chain[0], &chain[1..], &name(&host), &[], at())
            .expect_err(&host);
        assert!(is_distrusted(&err), "{host}: {err:?}");
    }
}

#[test]
fn enforced_refuses_a_leaf_sent_without_its_intermediate() {
    // The OS might fetch the intermediate over AIA; webpki never does.
    let verifier = enforced(&trusted_issuer_roots(), true);
    for (host, chain) in published_chains() {
        let err = verifier
            .verify_server_cert(&chain[0], &[], &name(&host), &[], at())
            .expect_err(&host);
        assert_eq!(
            err,
            rustls::Error::InvalidCertificate(CertificateError::UnknownIssuer),
            "{host}"
        );
    }
}

// ── Impersonation roots (BoringSSL path) ────────────────────────────────────

#[test]
fn issuer_filter_drops_exactly_the_four_issuers() {
    let control = webpki_root_certs::TLS_SERVER_ROOT_CERTS[0].clone();
    let mut bundle = all_issuer_roots();
    assert_eq!(bundle.len(), 4);
    bundle.push(control.clone());
    assert_eq!(without_emudhra_issuers(&bundle), vec![control]);
}

/// The raw EC point of a P-384 root, presented to rcgen as someone else's
/// public key (rcgen signs a certificate for it with the test CA's key).
#[derive(Debug)]
struct ForeignP384Key(Vec<u8>);

impl rcgen::PublicKeyData for ForeignP384Key {
    fn der_bytes(&self) -> &[u8] {
        &self.0
    }
    fn algorithm(&self) -> &'static rcgen::SignatureAlgorithm {
        &rcgen::PKCS_ECDSA_P384_SHA384
    }
}

fn test_ca() -> (
    CertificateDer<'static>,
    rcgen::Issuer<'static, rcgen::KeyPair>,
) {
    use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair};
    let key = KeyPair::generate().unwrap();
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params
        .distinguished_name
        .push(DnType::CommonName, "nab tls test CA");
    let cert = params.self_signed(&key).unwrap();
    (cert.der().clone(), Issuer::new(params, key))
}

#[test]
fn issuer_filter_drops_other_certificates_for_an_issuer_key_or_name() {
    use rcgen::{BasicConstraints, CertificateParams, DnType, DnValue, IsCa, KeyPair};

    let ecc_g3 = trusted_issuer_roots()[0].clone();
    let anchor = webpki::anchor_from_trusted_cert(&ecc_g3).unwrap();
    // SPKI value: AlgorithmIdentifier (18 bytes) then BIT STRING header (3).
    let point = anchor.subject_public_key_info.as_ref()[21..].to_vec();
    assert_eq!(point.len(), 97, "uncompressed P-384 point");
    let (control, ca) = test_ca();

    // Same key as emSign ECC Root CA - G3, different name.
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params
        .distinguished_name
        .push(DnType::CommonName, "Unrelated name, eMudhra key");
    let same_key = params.signed_by(&ForeignP384Key(point), &ca).unwrap();
    assert_eq!(spki_sha256(same_key.der()), spki_sha256(&ecc_g3));

    // Same name as emSign ECC Root CA - G3, different key.
    let printable = |s: &str| DnValue::PrintableString(s.try_into().unwrap());
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    // Start empty: rcgen's default name already holds a CN, which would keep
    // CN first instead of the root's C, OU, O, CN order.
    params.distinguished_name = rcgen::DistinguishedName::new();
    let dn = &mut params.distinguished_name;
    dn.push(DnType::CountryName, printable("IN"));
    dn.push(DnType::OrganizationalUnitName, printable("emSign PKI"));
    dn.push(
        DnType::OrganizationName,
        printable("eMudhra Technologies Limited"),
    );
    dn.push(DnType::CommonName, printable("emSign ECC Root CA - G3"));
    let same_name = params.self_signed(&KeyPair::generate().unwrap()).unwrap();
    assert_eq!(
        webpki::anchor_from_trusted_cert(same_name.der())
            .unwrap()
            .subject
            .as_ref(),
        anchor.subject.as_ref(),
        "the constructed name must encode exactly like the real root's"
    );

    let bundle = vec![
        same_key.der().clone(),
        same_name.der().clone(),
        control.clone(),
    ];
    assert_eq!(without_emudhra_issuers(&bundle), vec![control]);
}

#[test]
fn embedded_issuer_roots_match_the_pinned_hashes() {
    use rustls::pki_types::pem::PemObject as _;
    use std::collections::BTreeSet;

    let embedded: BTreeSet<[u8; 32]> =
        CertificateDer::pem_slice_iter(EMUDHRA_ISSUERS_PEM.as_bytes())
            .map(|cert| sha256(&cert.unwrap()))
            .collect();
    let pinned: BTreeSet<[u8; 32]> = EMUDHRA_ISSUER_SHA256.iter().copied().collect();
    assert_eq!(embedded.len(), 4);
    assert!(
        embedded == pinned,
        "src/tls/emudhra-issuers.pem does not match EMUDHRA_ISSUER_SHA256"
    );
    assert_eq!(emudhra_issuer_identities().len(), 4);
}

#[test]
fn native_verdict_refuses_an_empty_chain() {
    let err = native_chain_verdict(std::iter::empty::<&[u8]>()).unwrap_err();
    assert!(
        matches!(err, rustls::Error::General(ref m) if m.contains("empty")),
        "{err:?}"
    );
}

#[test]
fn native_verdict_refuses_an_unreadable_certificate() {
    let err = native_chain_verdict([b"not a certificate".as_slice()]).unwrap_err();
    assert!(
        matches!(err, rustls::Error::General(ref m) if m.contains("no readable public key")),
        "{err:?}"
    );
}

#[test]
fn native_verdict_refuses_published_chains_and_passes_a_clean_one() {
    for (host, chain) in published_chains() {
        assert_eq!(
            native_chain_verdict(chain.iter().map(AsRef::as_ref)),
            Err(rustls::Error::InvalidCertificate(CertificateError::Revoked)),
            "{host}"
        );
    }
    let pki = test_pki();
    assert_eq!(
        native_chain_verdict([pki.leaf.as_ref(), pki.ca.as_ref()]),
        Ok(())
    );
}

#[test]
fn boringssl_with_impersonate_roots_refuses_every_published_chain() {
    let roots = impersonate_roots();
    assert!(
        roots.len() > 100,
        "bundle unexpectedly small: {}",
        roots.len()
    );
    for (host, chain) in published_chains() {
        // 20 = X509_V_ERR_UNABLE_TO_GET_ISSUER_CERT_LOCALLY.
        assert_eq!(boringssl_verify(&roots, &chain, &host), Err(20), "{host}");
    }
    // Control: the same store plus the issuer roots accepts them.
    let mut with_issuers = roots;
    with_issuers.extend(trusted_issuer_roots());
    for (host, chain) in published_chains() {
        assert_eq!(
            boringssl_verify(&with_issuers, &chain, &host),
            Ok(()),
            "{host}"
        );
    }
}

// ── ALPN ────────────────────────────────────────────────────────────────────

#[test]
fn alpn_matches_transport() {
    let cases: [(Alpn, &[&[u8]]); 5] = [
        (Alpn::Http1, &[b"http/1.1"]),
        (Alpn::Http2, &[b"h2"]),
        (Alpn::Http1And2, &[b"h2", b"http/1.1"]),
        (Alpn::H3, &[b"h3"]),
        (Alpn::None, &[]),
    ];
    for (alpn, want) in cases {
        let want: Vec<Vec<u8>> = want.iter().map(|p| p.to_vec()).collect();
        assert_eq!(client_config(alpn).alpn_protocols, want, "{alpn:?}");
    }
}

// ── Real handshakes through the shipped verifier stack ──────────────────────
//
// A throwaway CA from rcgen, a local rustls server, and reqwest with nab's
// preconfigured TLS. The OS verifier here is the real platform verifier
// (SecTrust on macOS, CryptoAPI on Windows, webpki on Linux).

struct TestPki {
    ca: CertificateDer<'static>,
    leaf: CertificateDer<'static>,
    key: rustls::pki_types::PrivateKeyDer<'static>,
}

fn test_pki() -> TestPki {
    use rcgen::{
        BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer,
        KeyPair, KeyUsagePurpose,
    };
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "nab tls test CA");
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let ca = ca_params.self_signed(&ca_key).unwrap();
    let issuer = Issuer::new(ca_params, ca_key);

    let leaf_key = KeyPair::generate().unwrap();
    let mut leaf_params = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
    leaf_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let leaf = leaf_params.signed_by(&leaf_key, &issuer).unwrap();
    TestPki {
        ca: ca.der().clone(),
        leaf: leaf.der().clone(),
        key: rustls::pki_types::PrivatePkcs8KeyDer::from(leaf_key.serialize_der()).into(),
    }
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

/// Serve one HTTPS request on 127.0.0.1 with the test leaf.
async fn serve_once(pki: &TestPki) -> (u16, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut config = rustls::ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![pki.leaf.clone(), pki.ca.clone()], pki.key.clone_key())
        .unwrap();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        let Ok((tcp, _)) = listener.accept().await else {
            return;
        };
        let Ok(mut tls) = acceptor.accept(tcp).await else {
            return;
        };
        let mut buf = [0_u8; 2048];
        let _ = tls.read(&mut buf).await;
        let _ = tls
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok")
            .await;
        let _ = tls.shutdown().await;
    });
    (port, handle)
}

async fn get_via(verifier: EnforcedVerifier, port: u16) -> Result<String, String> {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let client = builder_with(Arc::new(verifier), Alpn::Http1)
        .resolve("localhost", addr)
        .build()
        .map_err(|e| e.to_string())?;
    let response = client
        .get(format!("https://localhost:{port}/"))
        .send()
        .await
        .map_err(|e| format!("{e:?}"))?;
    response.text().await.map_err(|e| e.to_string())
}

/// Reads one HTTP/1.1 request from `stream`: the head up to the blank line,
/// then as many body bytes as its `Content-Length` says. Returns the head and
/// the body, or what had arrived when the peer closed or `deadline` passed.
pub(crate) async fn read_request<S>(stream: &mut S, deadline: Duration) -> (String, String)
where
    S: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;

    let mut request = Vec::new();
    let read = async {
        let mut buf = [0_u8; 4096];
        loop {
            if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&request[..end]);
                let length: usize = head
                    .lines()
                    .filter_map(|l| l.split_once(':'))
                    .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, v)| v.trim().parse().ok())
                    .unwrap_or(0);
                if request.len() >= end + 4 + length {
                    break;
                }
            }
            match stream.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => request.extend_from_slice(&buf[..n]),
            }
        }
    };
    let _ = tokio::time::timeout(deadline, read).await;
    let text = String::from_utf8_lossy(&request).into_owned();
    match text.split_once("\r\n\r\n") {
        Some((head, body)) => (head.to_owned(), body.to_owned()),
        None => (text, String::new()),
    }
}

/// An HTTPS login server on 127.0.0.1 for the test leaf. It reads the first
/// request (see [`read_request`]), answers it with `reply`, and the handle
/// returns its head and body (both empty when no client connects within
/// 5 s). The factory builds a reqwest builder (through nab's enforced
/// verifier) that trusts the test CA and maps `localhost` to the server, so a
/// login client can reach it.
pub(crate) async fn https_login_server(
    reply: String,
) -> (
    u16,
    impl Fn() -> reqwest::ClientBuilder,
    tokio::task::JoinHandle<(String, String)>,
) {
    https_login_server_after(Duration::ZERO, reply).await
}

/// [`https_login_server`] that holds `reply` for `delay` after reading the
/// request, as a slow hop does under load.
pub(crate) async fn https_login_server_after(
    delay: Duration,
    reply: String,
) -> (
    u16,
    impl Fn() -> reqwest::ClientBuilder,
    tokio::task::JoinHandle<(String, String)>,
) {
    let (port, builder, requests) = https_login_server_sequence(delay, vec![reply]).await;
    let first = tokio::spawn(async move {
        requests
            .await
            .unwrap()
            .into_iter()
            .next()
            .unwrap_or_default()
    });
    (port, builder, first)
}

/// [`https_login_server_after`] for a run of requests: the n-th connection
/// is answered with the n-th reply (replies should say `Connection: close`).
/// The handle returns the head and body of every request it got, in order,
/// and stops at the first client that does not come within 5 s.
pub(crate) async fn https_login_server_sequence(
    delay: Duration,
    replies: Vec<String>,
) -> (
    u16,
    impl Fn() -> reqwest::ClientBuilder,
    tokio::task::JoinHandle<Vec<(String, String)>>,
) {
    use tokio::io::AsyncWriteExt;

    let pki = test_pki();
    let mut config = rustls::ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![pki.leaf.clone(), pki.ca.clone()], pki.key.clone_key())
        .unwrap();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        // A client that never connects, or never finishes its request, must
        // fail the test, not hang it.
        let idle = Duration::from_secs(5);
        let mut seen = Vec::new();
        for reply in replies {
            let Ok(Ok((tcp, _))) = tokio::time::timeout(idle, listener.accept()).await else {
                break;
            };
            let Ok(mut tls) = acceptor.accept(tcp).await else {
                break;
            };
            seen.push(read_request(&mut tls, idle).await);
            tokio::time::sleep(delay).await;
            let _ = tls.write_all(reply.as_bytes()).await;
            let _ = tls.shutdown().await;
        }
        seen
    });
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let ca = pki.ca;
    let builder = move || {
        let verifier = EnforcedVerifier::new(
            store(std::slice::from_ref(&ca)),
            os_trusting(&ca),
            NativeChainCheck::Enabled,
        )
        .unwrap();
        builder_with(Arc::new(verifier), Alpn::Http1).resolve("localhost", addr)
    };
    (port, builder, handle)
}

fn os_trusting(ca: &CertificateDer<'static>) -> Arc<dyn ServerCertVerifier> {
    Arc::new(
        rustls_platform_verifier::Verifier::new_with_extra_roots([ca.clone()], provider()).unwrap(),
    )
}

#[tokio::test]
async fn handshake_accepts_a_legitimate_chain() {
    let pki = test_pki();
    let (port, server) = serve_once(&pki).await;
    let verifier = EnforcedVerifier::new(
        store(std::slice::from_ref(&pki.ca)),
        os_trusting(&pki.ca),
        NativeChainCheck::Enabled,
    )
    .unwrap();
    assert_eq!(get_via(verifier, port).await, Ok("ok".to_owned()));
    server.await.unwrap();
}

#[tokio::test]
async fn handshake_fails_when_the_os_verifier_rejects() {
    // webpki trusts the test CA; the OS verifier does not.
    let pki = test_pki();
    let (port, server) = serve_once(&pki).await;
    let os = Arc::new(rustls_platform_verifier::Verifier::new(provider()).unwrap());
    let verifier = EnforcedVerifier::new(
        store(std::slice::from_ref(&pki.ca)),
        os,
        NativeChainCheck::Enabled,
    )
    .unwrap();
    let err = get_via(verifier, port)
        .await
        .expect_err("OS rejection must fail");
    // SecTrust and CryptoAPI word the refusal differently from webpki (the
    // Linux platform verifier: InvalidCertificate(UnknownIssuer)); all name
    // the certificate.
    assert!(err.to_ascii_lowercase().contains("certificate"), "{err}");
    server.await.unwrap();
}

#[tokio::test]
async fn handshake_fails_when_webpki_rejects() {
    // The OS verifier trusts the test CA; the webpki gate does not.
    let pki = test_pki();
    let (port, server) = serve_once(&pki).await;
    let unrelated = webpki_root_certs::TLS_SERVER_ROOT_CERTS[0].clone();
    let verifier = EnforcedVerifier::new(
        store(&[unrelated]),
        os_trusting(&pki.ca),
        NativeChainCheck::Enabled,
    )
    .unwrap();
    let err = get_via(verifier, port)
        .await
        .expect_err("webpki rejection must fail");
    assert!(err.contains("UnknownIssuer"), "{err}");
    server.await.unwrap();
}

#[tokio::test]
async fn shipped_client_config_refuses_an_untrusted_server() {
    // The production verifier (system and bundled roots) does not know the test CA.
    let pki = test_pki();
    let (port, server) = serve_once(&pki).await;
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let client = reqwest_builder(Alpn::Http1)
        .resolve("localhost", addr)
        .build()
        .unwrap();
    let err = client
        .get(format!("https://localhost:{port}/"))
        .send()
        .await
        .expect_err("untrusted CA must fail");
    assert!(format!("{err:?}").contains("UnknownIssuer"), "{err:?}");
    server.await.unwrap();
}

// ── The main client negotiates ALPN (MIK-11308) ─────────────────────────────

/// Accept one TCP connection, read the `ClientHello` and return the ALPN
/// protocols it offered; the handshake is then dropped. Returns an empty list
/// if no client completes a hello within 10 s, so the test fails instead of hanging.
async fn offered_alpn() -> (u16, tokio::task::JoinHandle<Vec<Vec<u8>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let (tcp, _) = listener.accept().await.unwrap();
            let start =
                tokio_rustls::LazyConfigAcceptor::new(rustls::server::Acceptor::default(), tcp)
                    .await
                    .unwrap();
            start
                .client_hello()
                .alpn()
                .map(|protocols| protocols.map(<[u8]>::to_vec).collect())
                .unwrap_or_default()
        })
        .await
        .unwrap_or_default()
    });
    (port, handle)
}

#[tokio::test]
async fn main_client_offers_h2_and_http11() {
    let (port, server) = offered_alpn().await;
    let client = crate::http_client::AcceleratedClient::new().unwrap();
    let _ = client.fetch(&format!("https://localhost:{port}/")).await;
    assert_eq!(
        server.await.unwrap(),
        vec![b"h2".to_vec(), b"http/1.1".to_vec()]
    );
}

/// MIK-11450 UPB.12 (PR 490): a plain `http` URL is spoken in HTTP/1.1 by the
/// main client: no HTTP/2 prior-knowledge preface and no upgrade request.
#[tokio::test]
async fn the_main_client_speaks_http11_to_a_plain_http_url() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (mut tcp, _) = listener.accept().await.unwrap();
        let mut seen = Vec::new();
        let mut chunk = [0u8; 1024];
        while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = tcp.read(&mut chunk).await.unwrap();
            if n == 0 {
                break;
            }
            seen.extend_from_slice(&chunk[..n]);
        }
        tcp.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            .await
            .unwrap();
        seen
    });
    let client = crate::http_client::AcceleratedClient::new().unwrap();
    let response = client
        .fetch(&format!("http://127.0.0.1:{port}/"))
        .await
        .unwrap();
    assert_eq!(response.version(), reqwest::Version::HTTP_11);
    assert_eq!(response.text().await.unwrap(), "ok");
    let head = String::from_utf8_lossy(&server.await.unwrap()).to_lowercase();
    assert!(head.starts_with("get / http/1.1\r\n"), "{head:?}");
    // An h2c upgrade is an Upgrade header naming h2c, with HTTP2-Settings
    // beside it. The browser profile's own Upgrade-Insecure-Requests is a
    // different header and stays.
    assert!(
        !head.contains("\r\nupgrade:") && !head.contains("\r\nhttp2-settings:"),
        "{head:?}"
    );
}

#[tokio::test]
async fn http11_only_server_completes_with_the_main_clients_alpn_offer() {
    // Same ALPN offer as the main client (see the test above), but trusting the
    // test CA so the whole fetch succeeds offline. The live Firebase test below
    // covers the real `AcceleratedClient` against a real HTTP/1.1-only host.
    let pki = test_pki();
    let (port, server) = serve_once(&pki).await;
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let verifier = EnforcedVerifier::new(
        store(std::slice::from_ref(&pki.ca)),
        os_trusting(&pki.ca),
        NativeChainCheck::Enabled,
    )
    .unwrap();
    let client = builder_with(Arc::new(verifier), Alpn::Http1And2)
        .resolve("localhost", addr)
        .build()
        .unwrap();
    let body = client
        .get(format!("https://localhost:{port}/"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(body, "ok");
    server.await.unwrap();
}

/// The Firebase host of MIK-11308 serves HTTP/1.1 only.
#[tokio::test]
#[ignore = "live network"]
async fn main_client_fetches_hacker_news_firebase() {
    let client = crate::http_client::AcceleratedClient::new().unwrap();
    let response = client
        .fetch("https://hacker-news.firebaseio.com/v0/maxitem.json")
        .await
        .unwrap();
    assert!(response.status().is_success(), "{}", response.status());
}

// ── Native chain probe (macOS SecTrust, Windows CryptoAPI) ──────────────────

#[cfg(any(target_os = "macos", windows))]
#[test]
fn native_chain_probe_flags_every_published_chain() {
    for (host, chain) in published_chains() {
        assert_eq!(
            native_chain_check(&chain, &name(&host)),
            Err(rustls::Error::InvalidCertificate(CertificateError::Revoked)),
            "{host}"
        );
    }
}

#[cfg(any(target_os = "macos", windows))]
#[test]
fn native_chain_probe_passes_a_clean_chain() {
    let pki = test_pki();
    assert_eq!(
        native_chain_check(&[pki.leaf, pki.ca], &name("localhost")),
        Ok(())
    );
}
