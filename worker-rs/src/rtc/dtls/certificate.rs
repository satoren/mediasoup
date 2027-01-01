use crate::error::{ms_new_error, Error, Result};
use crate::logger::ms_debug_tag;
use crate::rtc::consts::OUTGOING_DTLS_PACKET_MAX_SIZE;
use crate::rtc::dtls::{DtlsFingerprint, DtlsFingerprintAlgorithm};
use crate::types::CertificateStats;
use crate::utils::crypto::random_index;
use base64ct::{Base64, Encoding};
use der::DateTime;
use dimpl::crypto::rust_crypto;
use dimpl::crypto::{Buf, CryptoProvider, Dtls13CipherSuite, SignatureScheme};
use dimpl::{Config, NamedGroup};
use sha1::{Digest, Sha1};
use sha2::{Sha224, Sha256, Sha384, Sha512};
use std::fmt::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use std::{fs, io};

const MS_CLASS: &str = "RTC::DTLS::DtlsTransport";

const FINGERPRINT_ALGORITHMS: [DtlsFingerprintAlgorithm; 5] = [
    DtlsFingerprintAlgorithm::Sha1,
    DtlsFingerprintAlgorithm::Sha224,
    DtlsFingerprintAlgorithm::Sha256,
    DtlsFingerprintAlgorithm::Sha384,
    DtlsFingerprintAlgorithm::Sha512,
];
/// Time until a flight is retransmitted, doubled on every retransmission.
const RETRANSMISSION_START_TIMEOUT: Duration = Duration::from_millis(100);
const MAX_RETRANSMISSIONS: usize = 8;
/// About what the C++ worker takes to give up.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(37);
/// Datagrams, so that huge certificates can be exchanged.
const MAX_QUEUE_LEN: usize = 64;
/// From the most to the least preferred.
///
/// NOTE: X25519MLKEM768 is post-quantum and just exists in DTLS 1.3. As server it needs a 10% more of
/// CPU time than X25519 and sends another datagram. As client it also takes another round trip, since
/// dimpl first sends a classical key share and waits for the server to ask for the other one. See
/// `bench_dtls_handshake()`.
const KEY_EXCHANGE_GROUPS: [NamedGroup; 4] = [
    NamedGroup::X25519MLKEM768,
    NamedGroup::X25519,
    NamedGroup::Secp256r1,
    NamedGroup::Secp384r1,
];
/// Those of DTLS 1.3. Just the ones with AES-GCM, which all endpoints support since
/// TLS_AES_128_GCM_SHA256 is mandatory (RFC 8446 section 9.1).
const DTLS13_CIPHER_SUITES: [Dtls13CipherSuite; 2] = [
    Dtls13CipherSuite::AES_128_GCM_SHA256,
    Dtls13CipherSuite::AES_256_GCM_SHA384,
];
/// 10 years.
const CERTIFICATE_VALIDITY: Duration = Duration::from_secs(315_360_000);

/// Certificate used by one of the peers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DtlsCertificate {
    /// Id of its stats.
    pub(crate) stats_id: String,
    /// SHA-256 one.
    pub(crate) fingerprint: DtlsFingerprint,
    /// Certificate in DER format, encoded in base64.
    pub(crate) base64: String,
    pub(crate) pem: String,
}

impl DtlsCertificate {
    pub(super) fn from_der(der: &[u8]) -> Self {
        let fingerprint = compute_fingerprint(der, DtlsFingerprintAlgorithm::Sha256);
        let base64 = Base64::encode_string(der);
        let mut pem = String::from("-----BEGIN CERTIFICATE-----\n");
        let mut rest = base64.as_str();

        while !rest.is_empty() {
            let (line, next) = rest.split_at(rest.len().min(64));

            pem.push_str(line);
            pem.push('\n');
            rest = next;
        }

        pem.push_str("-----END CERTIFICATE-----\n");

        Self {
            stats_id: format!("certificate-{}", fingerprint.value),
            fingerprint,
            base64,
            pem,
        }
    }

    pub(crate) fn stats(&self, timestamp_ms: i64) -> CertificateStats {
        CertificateStats {
            id: self.stats_id.clone(),
            timestamp: timestamp_ms,
            fingerprint: self.fingerprint.value.clone(),
            fingerprint_algorithm: self.fingerprint.algorithm,
            base64_certificate: self.base64.clone(),
        }
    }
}

/// What all the DTLS transports of a Worker share, mainly the local certificate.
pub(crate) struct DtlsContext {
    pub(super) config: Arc<Config>,
    pub(super) key_pair: dimpl::DtlsCertificate,
    certificate: DtlsCertificate,
    fingerprints: Vec<DtlsFingerprint>,
    /// To test how we deal with peers that just support a version.
    #[cfg(test)]
    pub(crate) only_version: Option<dimpl::ProtocolVersion>,
}

impl DtlsContext {
    /// Generates a self-signed certificate.
    pub(crate) fn generate() -> Result<Self> {
        let subject = format!("mediasoup{}", 100_000 + random_index(900_000));

        Self::generate_with_subject(&subject)
    }

    /// `subject` must be shorter than 16 KB.
    pub(super) fn generate_with_subject(subject: &str) -> Result<Self> {
        let provider = rust_crypto::default_provider();
        let key_pair =
            generate_key_pair(&provider, subject, SystemTime::now()).map_err(|error| {
                ms_new_error!(
                    "GenerateCertificateAndPrivateKey",
                    "DTLS certificate and private key generation failed: {error}"
                )
            })?;

        Self::new(provider, key_pair)
    }

    /// Reads a certificate and its private key from PEM files.
    pub(crate) fn from_files(certificate_file: &Path, private_key_file: &Path) -> Result<Self> {
        const FUNC: &str = "ReadCertificateAndPrivateKeyFromFiles";

        let read = |file: &Path, labels: &[&str]| {
            let pem = fs::read_to_string(file).map_err(|error| read_error(file, &error))?;

            decode_pem(&pem, labels).ok_or_else(|| {
                ms_new_error!(
                    FUNC,
                    "no valid {} found in PEM file '{}'",
                    labels[0],
                    file.display()
                )
            })
        };

        fn read_error(file: &Path, error: &io::Error) -> Error {
            ms_new_error!(
                FUNC,
                "error reading DTLS PEM file '{}': {error}",
                file.display()
            )
        }

        let key_pair = dimpl::DtlsCertificate {
            certificate: read(certificate_file, &["CERTIFICATE"])?,
            private_key: read(private_key_file, &["PRIVATE KEY", "EC PRIVATE KEY"])?,
        };

        Self::new(rust_crypto::default_provider(), key_pair)
    }

    fn new(provider: CryptoProvider, key_pair: dimpl::DtlsCertificate) -> Result<Self> {
        const FUNC: &str = "CreateSslCtx";

        check_key_pair(&provider, &key_pair).map_err(|error| {
            ms_new_error!(
                FUNC,
                "invalid DTLS certificate and private key, they must match and be ECDSA with curve P-256 or P-384: {error}"
            )
        })?;

        let config = build_config(provider, &KEY_EXCHANGE_GROUPS)
            .map_err(|error| ms_new_error!(FUNC, "DTLS context creation failed: {error}"))?;
        let fingerprints: Vec<_> = FINGERPRINT_ALGORITHMS
            .into_iter()
            .map(|algorithm| compute_fingerprint(&key_pair.certificate, algorithm))
            .collect();

        for fingerprint in &fingerprints {
            ms_debug_tag!(
                Dtls,
                "GenerateFingerprints",
                "{:?} fingerprint: {}",
                fingerprint.algorithm,
                fingerprint.value
            );
        }

        Ok(Self {
            config: Arc::new(config),
            certificate: DtlsCertificate::from_der(&key_pair.certificate),
            key_pair,
            fingerprints,
            #[cfg(test)]
            only_version: None,
        })
    }

    /// As [`Self::generate()`], but with other key exchange groups.
    #[cfg(test)]
    pub(crate) fn generate_with_groups(groups: &[NamedGroup]) -> Self {
        let mut context = Self::generate().unwrap();

        context.config = Arc::new(build_config(rust_crypto::default_provider(), groups).unwrap());

        context
    }

    /// Fingerprints of the local certificate, one per supported algorithm.
    pub(crate) fn fingerprints(&self) -> &[DtlsFingerprint] {
        &self.fingerprints
    }

    pub(crate) fn certificate(&self) -> &DtlsCertificate {
        &self.certificate
    }
}

fn build_config(provider: CryptoProvider, groups: &[NamedGroup]) -> Result<Config, dimpl::Error> {
    Config::builder()
        .with_crypto_provider(provider)
        .mtu(OUTGOING_DTLS_PACKET_MAX_SIZE)
        .max_queue_rx(MAX_QUEUE_LEN)
        .max_queue_tx(MAX_QUEUE_LEN)
        .flight_start_rto(RETRANSMISSION_START_TIMEOUT)
        .flight_retries(MAX_RETRANSMISSIONS)
        .handshake_timeout(HANDSHAKE_TIMEOUT)
        .kx_groups(groups)
        .dtls13_cipher_suites(&DTLS13_CIPHER_SUITES)
        .require_client_certificate(true)
        // ICE already proves that the peer owns its address.
        .use_server_cookie(false)
        .build()
}

/// Fingerprint in uppercase hexadecimal with colons.
pub(super) fn compute_fingerprint(
    certificate_der: &[u8],
    algorithm: DtlsFingerprintAlgorithm,
) -> DtlsFingerprint {
    let digest = match algorithm {
        DtlsFingerprintAlgorithm::Sha1 => Sha1::digest(certificate_der).to_vec(),
        DtlsFingerprintAlgorithm::Sha224 => Sha224::digest(certificate_der).to_vec(),
        DtlsFingerprintAlgorithm::Sha256 => Sha256::digest(certificate_der).to_vec(),
        DtlsFingerprintAlgorithm::Sha384 => Sha384::digest(certificate_der).to_vec(),
        DtlsFingerprintAlgorithm::Sha512 => Sha512::digest(certificate_der).to_vec(),
    };
    let mut value = String::with_capacity(digest.len() * 3);

    for byte in digest {
        let separator = if value.is_empty() { "" } else { ":" };

        write!(value, "{separator}{byte:02X}").expect("writing into a string cannot fail");
    }

    DtlsFingerprint { algorithm, value }
}

/// Ensures that the private key is the one of the certificate, by using both.
fn check_key_pair(
    provider: &CryptoProvider,
    key_pair: &dimpl::DtlsCertificate,
) -> Result<(), dimpl::CryptoError> {
    const DATA: &[u8] = b"mediasoup";

    let mut key = provider
        .key_provider
        .load_private_key(&key_pair.private_key)?;
    let mut signature = Buf::new();
    let hash = key.hash_algorithm();

    key.sign(DATA, hash, &mut signature)?;
    provider.signature_verification.verify_signature(
        &key_pair.certificate,
        DATA,
        &signature,
        hash,
        key.algorithm(),
    )
}

/// Generates an ECDSA P-256 key and a self-signed certificate for it.
fn generate_key_pair(
    provider: &CryptoProvider,
    subject: &str,
    now: SystemTime,
) -> Result<dimpl::DtlsCertificate, dimpl::CryptoError> {
    const SEQUENCE: u8 = 0x30;
    const SET: u8 = 0x31;
    const INTEGER: u8 = 0x02;
    const BIT_STRING: u8 = 0x03;
    const UTF8_STRING: u8 = 0x0C;
    const EXPLICIT_0: u8 = 0xA0;
    // Already encoded object identifiers.
    const ECDSA_WITH_SHA256: &[u8] = b"\x06\x08\x2A\x86\x48\xCE\x3D\x04\x03\x02";
    const EC_PUBLIC_KEY: &[u8] = b"\x06\x07\x2A\x86\x48\xCE\x3D\x02\x01";
    const P256: &[u8] = b"\x06\x08\x2A\x86\x48\xCE\x3D\x03\x01\x07";
    const ORGANIZATION_NAME: &[u8] = b"\x06\x03\x55\x04\x0A";
    const COMMON_NAME: &[u8] = b"\x06\x03\x55\x04\x03";

    let key = provider
        .key_provider
        .generate_signing_key(SignatureScheme::ECDSA_SECP256R1_SHA256)?;
    let subject = encode_der(UTF8_STRING, &[subject.as_bytes()]);
    let name = encode_der(
        SEQUENCE,
        &[
            &encode_der(
                SET,
                &[&encode_der(SEQUENCE, &[ORGANIZATION_NAME, &subject])],
            ),
            &encode_der(SET, &[&encode_der(SEQUENCE, &[COMMON_NAME, &subject])]),
        ],
    );
    // NOTE: The leading 0 avoids a negative number, and is not redundant if the next bit is set.
    let serial = (0x80_0000 + random_index(0x80_0000)).to_be_bytes();
    let validity = encode_der(
        SEQUENCE,
        &[
            &encode_der_time(now - CERTIFICATE_VALIDITY),
            &encode_der_time(now + CERTIFICATE_VALIDITY),
        ],
    );
    let public_key = encode_der(
        SEQUENCE,
        &[
            &encode_der(SEQUENCE, &[EC_PUBLIC_KEY, P256]),
            &encode_der(BIT_STRING, &[&[0], &key.public_key]),
        ],
    );
    let algorithm = encode_der(SEQUENCE, &[ECDSA_WITH_SHA256]);
    let certificate_info = encode_der(
        SEQUENCE,
        &[
            // Version 3.
            &encode_der(EXPLICIT_0, &[&encode_der(INTEGER, &[&[2]])]),
            &encode_der(INTEGER, &[&serial]),
            &algorithm,
            &name,
            &validity,
            &name,
            &public_key,
        ],
    );
    let mut signature = Buf::new();
    let mut signing_key = provider.key_provider.load_private_key(&key.private_key)?;
    let hash = signing_key.hash_algorithm();

    signing_key.sign(&certificate_info, hash, &mut signature)?;

    Ok(dimpl::DtlsCertificate {
        certificate: encode_der(
            SEQUENCE,
            &[
                &certificate_info,
                &algorithm,
                &encode_der(BIT_STRING, &[&[0], &signature]),
            ],
        ),
        private_key: key.private_key.clone(),
    })
}

/// Encodes a value, made of the given chunks, which must be shorter than 64 KB.
fn encode_der(tag: u8, chunks: &[&[u8]]) -> Vec<u8> {
    let value = chunks.concat();
    let [len_high, len_low] = (value.len() as u16).to_be_bytes();
    let mut encoded = match value.len() {
        0..0x80 => vec![tag, len_low],
        0x80..0x100 => vec![tag, 0x81, len_low],
        _ => vec![tag, 0x82, len_high, len_low],
    };

    encoded.extend_from_slice(&value);

    encoded
}

/// Times out of range are replaced by the closest valid one.
fn encode_der_time(time: SystemTime) -> Vec<u8> {
    const UTC_TIME: u8 = 0x17;
    const GENERALIZED_TIME: u8 = 0x18;

    let time =
        DateTime::from_system_time(time.max(SystemTime::UNIX_EPOCH)).unwrap_or(DateTime::INFINITY);
    let year = time.year();
    let rest = format!(
        "{:02}{:02}{:02}{:02}{:02}Z",
        time.month(),
        time.day(),
        time.hour(),
        time.minutes(),
        time.seconds()
    );

    // As required by RFC 5280.
    if year < 2050 {
        encode_der(UTC_TIME, &[format!("{:02}{rest}", year % 100).as_bytes()])
    } else {
        encode_der(GENERALIZED_TIME, &[format!("{year}{rest}").as_bytes()])
    }
}

/// Decodes the first block with one of the given labels.
fn decode_pem(pem: &str, labels: &[&str]) -> Option<Vec<u8>> {
    pem.split("-----BEGIN ").skip(1).find_map(|block| {
        let (label, rest) = block.split_once("-----")?;

        if !labels.contains(&label) {
            return None;
        }

        let (content, _) = rest.split_once("-----END ")?;
        let base64: String = content.split_ascii_whitespace().collect();

        Base64::decode_vec(&base64).ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const CERTIFICATE: &str = "tests/data/dtls-cert.pem";
    const KEY: &str = "tests/data/dtls-key.pem";
    /// Key of other certificate.
    const OTHER_KEY: &str = "tests/data/dtls-large-key.pem";

    #[test]
    fn generated_certificate() {
        let context = DtlsContext::generate().unwrap();
        let certificate = context.certificate();
        let fingerprints = context.fingerprints();

        assert_eq!(
            fingerprints
                .iter()
                .map(|fingerprint| fingerprint.value.len())
                .collect::<Vec<_>>(),
            [20, 28, 32, 48, 64].map(|len| len * 3 - 1)
        );
        assert_eq!(certificate.fingerprint, fingerprints[2]);
        assert_eq!(
            certificate.stats_id,
            format!("certificate-{}", fingerprints[2].value)
        );
        assert_eq!(
            decode_pem(&certificate.pem, &["CERTIFICATE"]).unwrap(),
            context.key_pair.certificate
        );
        assert_ne!(
            DtlsContext::generate().unwrap().fingerprints(),
            fingerprints
        );
        assert_eq!(certificate.stats(1).base64_certificate, certificate.base64);
    }

    #[test]
    fn certificate_from_files() {
        let context = DtlsContext::from_files(CERTIFICATE.as_ref(), KEY.as_ref()).unwrap();

        // Given by `openssl x509 -fingerprint`.
        for (fingerprint, expected) in context.fingerprints().iter().zip([
            "17:78:44:63:1D:34:BD:92:90:09:A8:34:9A:4D:02:CF:F0:FE:12:B5",
            "2F:DC:6B:F8:EB:11:0E:58:DA:64:10:82:AA:8D:11:FB:42:4F:13:0A:D6:2D:D4:20:71:6D:7D:CC",
            "51:59:F2:EE:6A:81:08:16:44:73:E1:00:B0:29:21:D0:BC:07:C0:B6:12:64:CE:3F:F7:DF:7B:50:07:4C:0C:04",
            "D3:D7:05:B8:DB:94:F8:65:4A:C4:EB:34:BC:CD:66:4C:9C:CD:A0:C2:16:29:5F:0B:A8:19:6E:B6:13:F8:50:33:BF:E4:D7:E2:07:08:2F:56:24:74:98:73:70:10:D5:9C",
            "04:95:78:B1:BB:22:63:21:B1:E0:91:99:AE:72:15:FA:5E:6E:0E:29:5D:E7:05:53:90:47:DA:89:07:4E:16:EC:41:2B:6B:F3:DF:6B:A9:99:86:08:8B:56:64:BA:3F:60:C7:D1:9A:1B:BE:9A:E5:53:02:D0:BE:0F:FA:0B:E7:D5",
        ]) {
            assert_eq!(fingerprint.value, expected);
        }

        assert_eq!(
            context.certificate().pem,
            fs::read_to_string(CERTIFICATE).unwrap()
        );

        for (certificate, key) in [
            (CERTIFICATE, OTHER_KEY),
            (KEY, KEY),
            (CERTIFICATE, CERTIFICATE),
            ("/notfound", KEY),
        ] {
            assert!(DtlsContext::from_files(certificate.as_ref(), key.as_ref()).is_err());
        }
    }

    #[test]
    fn pem() {
        let pem = "foo\n-----BEGIN EC PARAMETERS-----\nBggqhkjOPQMBBw==\n-----END EC PARAMETERS-----\n-----BEGIN EC PRIVATE KEY-----\nAQ\r\nID\n-----END EC PRIVATE KEY-----\n";

        assert_eq!(
            decode_pem(pem, &["PRIVATE KEY", "EC PRIVATE KEY"]),
            Some(vec![1, 2, 3])
        );
        assert_eq!(decode_pem(pem, &["CERTIFICATE"]), None);
        assert_eq!(
            decode_pem("-----BEGIN X-----\n$\n-----END X-----", &["X"]),
            None
        );
        assert_eq!(decode_pem("-----BEGIN X-----\nAQID", &["X"]), None);
    }

    #[test]
    fn der() {
        let time = |seconds| encode_der_time(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds));

        assert_eq!(time(1_700_000_000), b"\x17\x0D231114221320Z");
        assert_eq!(time(2_600_000_000), b"\x18\x0F20520522141320Z");
        assert_eq!(encode_der(4, &[&[0; 127]])[..3], [4, 127, 0]);
        assert_eq!(encode_der(4, &[&[0; 128]])[..4], [4, 0x81, 128, 0]);
        assert_eq!(encode_der(4, &[&[0; 256]])[..5], [4, 0x82, 1, 0, 0]);
    }
}
