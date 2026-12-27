// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! One TLS trust policy for the rustls connections nab opens.
//!
//! A certificate chain must pass rustls-webpki's own path building first
//! (rustls-webpki >= 0.103.16 hard-distrusts the eight compromised eMudhra
//! intermediates on every path it builds) and then the operating system's
//! verifier. On macOS and Windows the chain the OS builds is also checked
//! against the same SPKI list, because the OS may complete a chain the
//! server never sent.
//!
//! Invariant: the OS verifier is consulted only after webpki has accepted a
//! path on which no certificate, the leaf included, carries a distrusted SPKI.
//! webpki checks each path head and each anchor against its built-in list
//! during path building (rustls-webpki 0.103.16, `verify_cert.rs` lines 62-67
//! and 82-87), and builds only from the certificates the server sent plus the
//! trusted roots (no AIA fetch). The leaf's signature verifies only under its
//! issuer's key K, and K is therefore on a clean path to a trusted root. Any
//! chain the OS builds for the same leaf starts at a holder of K, so no OS
//! chain choice can admit a leaf signed by a compromised key; the native
//! chain check is defence in depth. Not covered: revoking a clean K (or the
//! leaf) remains the OS verifier's job.
//!
//! Exception: the Chrome DevTools (CDP) socket in `src/cmd/browser.rs` keeps
//! tokio-tungstenite's bundled public roots (webpki, so the same distrust
//! applies) instead of OS roots. The impersonation client (`BoringSSL`) gets
//! only a filtered root store from here; see `impersonate_roots`.

use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, RootCertStore, SignatureScheme};

/// ALPN protocols offered on a connection. reqwest keeps a preconfigured
/// config's ALPN as is, so each client picks the one matching its transport.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Alpn {
    /// `http/1.1` only.
    Http1,
    /// `h2` only (HTTP/2 prior knowledge).
    Http2,
    /// `h2`, then `http/1.1`.
    Http1And2,
    /// `h3` (QUIC).
    H3,
    /// No ALPN (WebSocket, raw TLS).
    None,
}

/// Whether the verifier also inspects the chain the OS builds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NativeChainCheck {
    Enabled,
    #[cfg_attr(not(test), allow(dead_code))]
    Disabled,
}

/// SHA-256 of the DER `SubjectPublicKeyInfo` of the eight compromised eMudhra
/// intermediates (<https://emudhra.we-have-a-problem.com>, impacted-intermediates.json).
/// The same list rustls-webpki 0.103.16 embeds; nab applies it to OS-built chains.
#[cfg(any(target_os = "macos", windows, test))]
const DISTRUSTED_SPKI_SHA256: [[u8; 32]; 8] = [
    // EM DV TLS CA - G3B
    [
        0xEB, 0xED, 0x64, 0x75, 0xC2, 0xC2, 0xD8, 0x0F, 0xCB, 0x19, 0x9F, 0x3F, 0xE8, 0xDD, 0x6E,
        0x6B, 0x3C, 0xE6, 0x0B, 0x77, 0xEB, 0x15, 0xD4, 0xE4, 0x2C, 0x3D, 0xEC, 0x0C, 0x6F, 0x5B,
        0x51, 0x05,
    ],
    // EM OV TLS CA - G3B
    [
        0x43, 0xBF, 0xFA, 0x19, 0xD6, 0xEF, 0x65, 0x14, 0x51, 0xF6, 0x84, 0x1E, 0x01, 0x99, 0x31,
        0xE9, 0x6F, 0x6F, 0x2E, 0xAE, 0xFF, 0x28, 0xAB, 0x4B, 0x6F, 0x1C, 0xE4, 0x57, 0x6D, 0xE2,
        0x71, 0x7B,
    ],
    // EM EV TLS CA - G3B
    [
        0xE0, 0x25, 0x4C, 0x7F, 0xCD, 0xC2, 0x65, 0xE2, 0xF0, 0xF8, 0xA4, 0x28, 0xDA, 0xBB, 0x75,
        0xAB, 0x4A, 0xE0, 0x39, 0xB4, 0x87, 0x2D, 0x62, 0xF5, 0xEE, 0x57, 0xF0, 0x87, 0x7D, 0x5A,
        0x8A, 0x41,
    ],
    // EM DV TLS CA - G3C
    [
        0x49, 0xDD, 0x35, 0x3D, 0xC2, 0xB9, 0x19, 0xA3, 0x77, 0x06, 0x45, 0x11, 0x7D, 0x0E, 0x60,
        0xC1, 0x61, 0x15, 0xE7, 0xD1, 0xBC, 0x25, 0x9E, 0xEF, 0xE7, 0x34, 0xB0, 0x0E, 0xA4, 0x34,
        0xFE, 0x5F,
    ],
    // EM OV TLS CA - G3C
    [
        0x63, 0xEC, 0xEF, 0xEE, 0x43, 0x1D, 0x49, 0x52, 0x3B, 0xC1, 0x13, 0x6C, 0x4E, 0x72, 0xD0,
        0x20, 0x6A, 0x47, 0x70, 0x86, 0xCA, 0xF6, 0x06, 0xCD, 0x5C, 0xF0, 0x25, 0x68, 0x6C, 0x10,
        0x9C, 0xF8,
    ],
    // EM EV TLS CA - G3C
    [
        0x5C, 0x06, 0x60, 0xA2, 0xB1, 0x64, 0x91, 0x0D, 0x8F, 0xF5, 0x89, 0xC1, 0x8E, 0x14, 0x55,
        0x2E, 0x9E, 0x0E, 0xC2, 0x37, 0xDC, 0xEF, 0xE2, 0xCB, 0x73, 0x6D, 0x41, 0xA4, 0x81, 0x1F,
        0x81, 0xA0,
    ],
    // EM OV CS CA - G3B
    [
        0xEC, 0x4F, 0xFA, 0x1A, 0xD0, 0xAC, 0x88, 0x08, 0x13, 0x14, 0xB7, 0xAA, 0xFF, 0xEF, 0x6A,
        0x91, 0xF9, 0x7C, 0xD5, 0x72, 0x91, 0xBB, 0x5B, 0xA6, 0x86, 0xC5, 0x41, 0x5F, 0x5E, 0xB4,
        0xF6, 0xB6,
    ],
    // EM OV CS CA - G3C
    [
        0x92, 0xC0, 0x63, 0xD6, 0x7E, 0x8F, 0x14, 0xDB, 0x71, 0xD2, 0x88, 0xE1, 0x12, 0x66, 0xFF,
        0xDA, 0xF6, 0x9C, 0xBF, 0x11, 0x5F, 0x7B, 0xAB, 0x14, 0xF3, 0xBC, 0x2F, 0x68, 0xD2, 0x5E,
        0x0E, 0x30,
    ],
];

/// SHA-256 of the roots that issued or cross-signed those intermediates
/// (roots.json): emSign Root TLS CA - G3, emSign Root CS CA - G3,
/// AAA Certificate Services, emSign ECC Root CA - G3.
const EMUDHRA_ISSUER_SHA256: [[u8; 32]; 4] = [
    // emSign Root TLS CA - G3
    [
        0x7D, 0xD7, 0x8D, 0x5F, 0x4F, 0x13, 0x45, 0x9A, 0x83, 0xDF, 0xF9, 0xAB, 0xBB, 0xA6, 0x2E,
        0xDB, 0xAF, 0x6F, 0x2D, 0x10, 0x2B, 0xF2, 0x57, 0xFD, 0x71, 0x2F, 0x4D, 0x9F, 0x27, 0x46,
        0xED, 0x8D,
    ],
    // emSign Root CS CA - G3
    [
        0xF2, 0xED, 0xAA, 0xFF, 0x3D, 0x9B, 0x70, 0x1F, 0xB4, 0xD1, 0x4C, 0x9F, 0x28, 0x5F, 0x8C,
        0x0B, 0xAD, 0x90, 0xFC, 0x3B, 0xCC, 0x1F, 0xA0, 0x7D, 0x47, 0xF4, 0x71, 0x8E, 0xDA, 0xBA,
        0x34, 0xA5,
    ],
    // AAA Certificate Services
    [
        0xD7, 0xA7, 0xA0, 0xFB, 0x5D, 0x7E, 0x27, 0x31, 0xD7, 0x71, 0xE9, 0x48, 0x4E, 0xBC, 0xDE,
        0xF7, 0x1D, 0x5F, 0x0C, 0x3E, 0x0A, 0x29, 0x48, 0x78, 0x2B, 0xC8, 0x3E, 0xE0, 0xEA, 0x69,
        0x9E, 0xF4,
    ],
    // emSign ECC Root CA - G3
    [
        0x86, 0xA1, 0xEC, 0xBA, 0x08, 0x9C, 0x4A, 0x8D, 0x3B, 0xBE, 0x27, 0x34, 0xC6, 0x12, 0xBA,
        0x34, 0x1D, 0x81, 0x3E, 0x04, 0x3C, 0xF9, 0xE8, 0xA8, 0x62, 0xCD, 0x5C, 0x57, 0xA3, 0x6B,
        0xBE, 0x6B,
    ],
];

#[derive(Debug)]
pub(crate) struct EnforcedVerifier {
    webpki: Arc<rustls::client::WebPkiServerVerifier>,
    os: Arc<dyn ServerCertVerifier>,
    native: NativeChainCheck,
}

impl EnforcedVerifier {
    pub(crate) fn new(
        roots: RootCertStore,
        os: Arc<dyn ServerCertVerifier>,
        native: NativeChainCheck,
    ) -> Result<Self, rustls::Error> {
        let webpki = rustls::client::WebPkiServerVerifier::builder_with_provider(
            Arc::new(roots),
            provider(),
        )
        .build()
        .map_err(|e| rustls::Error::General(format!("webpki verifier: {e}")))?;
        Ok(Self { webpki, os, native })
    }
}

impl ServerCertVerifier for EnforcedVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        // webpki builds its path only from what the server sent plus the
        // roots, and refuses any path through a distrusted SPKI. An omitted
        // compromised intermediate therefore fails here, before the OS
        // verifier could fetch it.
        self.webpki.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        )?;
        let verified = self.os.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        )?;

        #[cfg(any(target_os = "macos", windows))]
        if self.native == NativeChainCheck::Enabled {
            let mut certs = Vec::with_capacity(intermediates.len() + 1);
            certs.push(end_entity.clone());
            certs.extend(intermediates.iter().cloned());
            native_chain_check(&certs, server_name)?;
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        let _ = self.native;

        Ok(verified)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.webpki.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.webpki.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.webpki.supported_verify_schemes()
    }
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    // Explicit provider: install_default() would race other callers for the
    // process-wide default.
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

fn sha256(data: &[u8]) -> [u8; 32] {
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(data);
    let mut out = [0_u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// SHA-256 of a certificate's DER `SubjectPublicKeyInfo`.
fn spki_sha256(cert_der: &[u8]) -> Option<[u8; 32]> {
    let der = CertificateDer::from(cert_der);
    let anchor = webpki::anchor_from_trusted_cert(&der).ok()?;
    // webpki keeps the SPKI value without its SEQUENCE tag and length; the
    // published hashes cover the full DER encoding, so restore the header.
    let value = anchor.subject_public_key_info.as_ref();
    let mut spki = vec![0x30];
    if value.len() < 0x80 {
        spki.push(u8::try_from(value.len()).ok()?);
    } else {
        let len = value.len().to_be_bytes();
        let start = len.iter().position(|&b| b != 0).unwrap_or(len.len() - 1);
        spki.push(0x80 | u8::try_from(len.len() - start).ok()?);
        spki.extend_from_slice(&len[start..]);
    }
    spki.extend_from_slice(value);
    Some(sha256(&spki))
}

/// True when any certificate in `certs` carries a distrusted SPKI.
#[cfg(test)]
fn has_distrusted_spki<'a>(certs: impl IntoIterator<Item = &'a [u8]>) -> bool {
    certs
        .into_iter()
        .filter_map(spki_sha256)
        .any(|hash| DISTRUSTED_SPKI_SHA256.contains(&hash))
}

/// Verdict on an OS-built chain: refused when any certificate carries a
/// distrusted SPKI, when any certificate's key cannot be read, and when the
/// chain is empty, so nothing unexamined passes (fail closed).
#[cfg(any(target_os = "macos", windows, test))]
fn native_chain_verdict<'a>(ders: impl IntoIterator<Item = &'a [u8]>) -> Result<(), rustls::Error> {
    let mut seen = 0_usize;
    for der in ders {
        seen += 1;
        match spki_sha256(der) {
            None => {
                return Err(rustls::Error::General(
                    "a certificate in the OS-built chain has no readable public key".into(),
                ));
            }
            Some(hash) if DISTRUSTED_SPKI_SHA256.contains(&hash) => {
                return Err(rustls::Error::InvalidCertificate(
                    rustls::CertificateError::Revoked,
                ));
            }
            Some(_) => {}
        }
    }
    if seen == 0 {
        return Err(rustls::Error::General("the OS-built chain is empty".into()));
    }
    Ok(())
}

/// The four roots that issued or cross-signed the compromised intermediates
/// (public certificates from the advisory's roots.json).
const EMUDHRA_ISSUERS_PEM: &str = include_str!("tls/emudhra-issuers.pem");

/// Subject DER and SPKI hash of each issuing root.
fn emudhra_issuer_identities() -> Vec<(Vec<u8>, [u8; 32])> {
    use rustls::pki_types::pem::PemObject as _;
    CertificateDer::pem_slice_iter(EMUDHRA_ISSUERS_PEM.as_bytes())
        .filter_map(Result::ok)
        .filter_map(|cert| {
            let subject = webpki::anchor_from_trusted_cert(&cert)
                .ok()?
                .subject
                .as_ref()
                .to_vec();
            Some((subject, spki_sha256(&cert)?))
        })
        .collect()
}

/// The bundle minus every certificate for an issuing root: the same
/// certificate, the same key under another name, or the same name with
/// another key. `BoringSSL` offers nab no verify hook, so this is the control
/// on the impersonation path; it cannot catch a cross-sign through a root
/// with a different name and key.
fn without_emudhra_issuers<'a>(bundle: &'a [CertificateDer<'a>]) -> Vec<CertificateDer<'a>> {
    let issuers = emudhra_issuer_identities();
    bundle
        .iter()
        .filter(|cert| {
            if EMUDHRA_ISSUER_SHA256.contains(&sha256(cert)) {
                return false;
            }
            let spki = spki_sha256(cert);
            let subject = webpki::anchor_from_trusted_cert(cert)
                .ok()
                .map(|anchor| anchor.subject.as_ref().to_vec());
            !issuers.iter().any(|(issuer_subject, issuer_spki)| {
                spki.as_ref() == Some(issuer_spki) || subject.as_ref() == Some(issuer_subject)
            })
        })
        .cloned()
        .collect()
}

/// Roots for the `BoringSSL` impersonation client (wreq has no verify hook, so
/// its root store is the only control there).
#[cfg_attr(not(feature = "impersonate"), allow(dead_code))]
pub(crate) fn impersonate_roots() -> Vec<CertificateDer<'static>> {
    without_emudhra_issuers(webpki_root_certs::TLS_SERVER_ROOT_CERTS)
}

fn config_with(verifier: Arc<dyn ServerCertVerifier>, alpn: Alpn) -> rustls::ClientConfig {
    let mut config = rustls::ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .expect("aws-lc-rs supports rustls' default protocol versions")
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    config.alpn_protocols = match alpn {
        Alpn::Http1 => vec![b"http/1.1".to_vec()],
        Alpn::Http2 => vec![b"h2".to_vec()],
        Alpn::Http1And2 => vec![b"h2".to_vec(), b"http/1.1".to_vec()],
        Alpn::H3 => vec![b"h3".to_vec()],
        Alpn::None => Vec::new(),
    };
    config
}

#[allow(
    clippy::disallowed_methods,
    reason = "the one place reqwest clients get their TLS config"
)]
fn builder_with(verifier: Arc<dyn ServerCertVerifier>, alpn: Alpn) -> reqwest::ClientBuilder {
    reqwest::Client::builder().tls_backend_preconfigured(config_with(verifier, alpn))
}

/// Refuses every handshake. Stands in when the production verifier cannot be
/// built (for example no OS roots), so connections fail closed with the cause.
#[derive(Debug)]
struct Unavailable(String);

impl ServerCertVerifier for Unavailable {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Err(rustls::Error::General(self.0.clone()))
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General(self.0.clone()))
    }

    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General(self.0.clone()))
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Anchors for the webpki gate: OS roots plus the bundled public roots.
/// The bundle covers Windows, whose ROOT store fills lazily.
#[allow(
    clippy::disallowed_methods,
    reason = "src/tls.rs is the one place that loads OS roots"
)]
fn webpki_roots() -> RootCertStore {
    let mut roots = RootCertStore::empty();
    roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    #[cfg(windows)]
    if let Ok(machine) = schannel::cert_store::CertStore::open_local_machine("ROOT") {
        roots.add_parsable_certificates(
            machine
                .certs()
                .map(|cert| CertificateDer::from(cert.to_der().to_vec())),
        );
    }
    roots.add_parsable_certificates(webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter().cloned());
    roots
}

fn production_verifier() -> Arc<dyn ServerCertVerifier> {
    static VERIFIER: std::sync::OnceLock<Arc<dyn ServerCertVerifier>> = std::sync::OnceLock::new();
    VERIFIER
        .get_or_init(|| {
            let built = rustls_platform_verifier::Verifier::new(provider()).and_then(|os| {
                EnforcedVerifier::new(webpki_roots(), Arc::new(os), NativeChainCheck::Enabled)
            });
            match built {
                Ok(verifier) => Arc::new(verifier),
                Err(e) => Arc::new(Unavailable(format!("TLS verifier unavailable: {e}"))),
            }
        })
        .clone()
}

/// The rustls config every nab rustls connection uses.
pub(crate) fn client_config(alpn: Alpn) -> rustls::ClientConfig {
    config_with(production_verifier(), alpn)
}

/// A reqwest builder whose TLS goes through nab's enforced verifier. Do not
/// call `use_rustls_tls()` or other TLS backend setters on it: they replace
/// the preconfigured config.
pub fn reqwest_builder(alpn: Alpn) -> reqwest::ClientBuilder {
    builder_with(production_verifier(), alpn)
}

/// Blocking counterpart of [`reqwest_builder`].
#[allow(
    clippy::disallowed_methods,
    reason = "the one place blocking reqwest clients get their TLS config"
)]
pub(crate) fn blocking_builder(alpn: Alpn) -> reqwest::blocking::ClientBuilder {
    reqwest::blocking::Client::builder().tls_backend_preconfigured(client_config(alpn))
}

/// Checks the chain macOS builds for `certs` (leaf first). `SecTrust` may
/// add certificates the server never sent (AIA fetch, keychain cache). Its
/// trust verdict is ignored here: the platform verifier has already ruled;
/// this inspects the chain `SecTrust` builds. Any failure refuses (fail
/// closed).
///
/// This is defence in depth. The webpki gate has already accepted a path on
/// which the leaf's issuing key chains to a trusted root through no
/// distrusted key, so a different chain chosen by the OS cannot make a
/// forged leaf acceptable.
// ponytail: a second SecTrust evaluation per handshake; fold into one
// evaluation if the platform verifier ever exposes its chain.
#[cfg(target_os = "macos")]
fn native_chain_check(
    certs: &[CertificateDer<'_>],
    server_name: &ServerName<'_>,
) -> Result<(), rustls::Error> {
    use security_framework::certificate::SecCertificate;
    use security_framework::policy::SecPolicy;
    use security_framework::secure_transport::SslProtocolSide;
    use security_framework::trust::SecTrust;

    let unavailable = |what: &str| rustls::Error::General(format!("native chain check: {what}"));
    let sec_certs = certs
        .iter()
        .map(|cert| SecCertificate::from_der(cert))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| unavailable("unparsable certificate"))?;
    let host = match server_name {
        ServerName::DnsName(name) => Some(name.as_ref()),
        _ => None,
    };
    let policy = SecPolicy::create_ssl(SslProtocolSide::SERVER, host);
    let trust = SecTrust::create_with_certificates(&sec_certs, &[policy])
        .map_err(|_| unavailable("SecTrust creation failed"))?;
    let _verdict = trust.evaluate_with_error();
    let chain: Vec<Vec<u8>> = trust.chain().iter().map(SecCertificate::to_der).collect();
    native_chain_verdict(chain.iter().map(Vec::as_slice))
}

/// Windows counterpart: the chain CryptoAPI builds (`CertGetCertificateChain`,
/// which may also fetch over AIA). Errors count as distrusted (fail closed).
#[cfg(windows)]
#[allow(unsafe_code)]
fn native_chain_check(
    certs: &[CertificateDer<'_>],
    _server_name: &ServerName<'_>,
) -> Result<(), rustls::Error> {
    use windows_sys::Win32::Security::Cryptography::{
        CERT_CHAIN_CONTEXT, CERT_CHAIN_PARA, CERT_STORE_ADD_ALWAYS, CERT_STORE_PROV_MEMORY,
        CertAddEncodedCertificateToStore, CertCloseStore, CertCreateCertificateContext,
        CertFreeCertificateChain, CertFreeCertificateContext, CertGetCertificateChain,
        CertOpenStore, PKCS_7_ASN_ENCODING, X509_ASN_ENCODING,
    };

    let unavailable = |what: &str| rustls::Error::General(format!("native chain check: {what}"));
    let Some((leaf, rest)) = certs.split_first() else {
        return Err(unavailable("empty chain"));
    };
    let encoding = X509_ASN_ENCODING | PKCS_7_ASN_ENCODING;
    let leaf_len = u32::try_from(leaf.len()).map_err(|_| unavailable("oversized certificate"))?;
    // SAFETY: every handle comes from the matching CryptoAPI constructor, is
    // checked for null before use, and is freed exactly once below. Slices are
    // built from counts CryptoAPI returns with the chain context, and copied
    // out before the context is freed.
    let chain_ders = unsafe {
        let store = CertOpenStore(CERT_STORE_PROV_MEMORY, 0, 0, 0, std::ptr::null());
        if store.is_null() {
            return Err(unavailable("CertOpenStore failed"));
        }
        for cert in rest {
            let Ok(len) = u32::try_from(cert.len()) else {
                CertCloseStore(store, 0);
                return Err(unavailable("oversized certificate"));
            };
            let added = CertAddEncodedCertificateToStore(
                store,
                encoding,
                cert.as_ptr(),
                len,
                CERT_STORE_ADD_ALWAYS,
                std::ptr::null_mut(),
            );
            if added == 0 {
                CertCloseStore(store, 0);
                return Err(unavailable("CertAddEncodedCertificateToStore failed"));
            }
        }
        let leaf_ctx = CertCreateCertificateContext(encoding, leaf.as_ptr(), leaf_len);
        if leaf_ctx.is_null() {
            CertCloseStore(store, 0);
            return Err(unavailable("unparsable leaf certificate"));
        }
        let mut para: CERT_CHAIN_PARA = std::mem::zeroed();
        para.cbSize = u32::try_from(std::mem::size_of::<CERT_CHAIN_PARA>()).unwrap_or(u32::MAX);
        let mut chain: *mut CERT_CHAIN_CONTEXT = std::ptr::null_mut();
        let built = CertGetCertificateChain(
            std::ptr::null_mut(),
            leaf_ctx,
            std::ptr::null(),
            store,
            &para,
            0,
            std::ptr::null(),
            &mut chain,
        );
        let mut ders: Option<Vec<Vec<u8>>> = None;
        if built != 0 && !chain.is_null() {
            let mut collected = Vec::new();
            let simple_chains =
                std::slice::from_raw_parts((*chain).rgpChain, (*chain).cChain as usize);
            for &simple in simple_chains {
                let elements =
                    std::slice::from_raw_parts((*simple).rgpElement, (*simple).cElement as usize);
                for &element in elements {
                    let ctx = (*element).pCertContext;
                    collected.push(
                        std::slice::from_raw_parts(
                            (*ctx).pbCertEncoded,
                            (*ctx).cbCertEncoded as usize,
                        )
                        .to_vec(),
                    );
                }
            }
            ders = Some(collected);
        }
        if !chain.is_null() {
            CertFreeCertificateChain(chain);
        }
        CertFreeCertificateContext(leaf_ctx);
        CertCloseStore(store, 0);
        ders
    };
    let chain_ders = chain_ders.ok_or_else(|| unavailable("CertGetCertificateChain failed"))?;
    native_chain_verdict(chain_ders.iter().map(Vec::as_slice))
}

#[cfg(test)]
pub(crate) mod tests;
