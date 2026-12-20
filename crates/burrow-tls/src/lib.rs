//! TLS for Burrow's `wss://` and Reef's `https://` addresses: TLS 1.3 with a hybrid post-quantum key
//! exchange, and nothing weaker to fall back to, so neither a network
//! attacker nor an old peer can talk a connection down to a classical one.
//!
//! A daemon is known by its pin, the fingerprint of the certificate it made
//! for itself, as ssh knows a host by its key: there is no authority to set
//! up. Without a pin, a server needs a certificate the web's authorities
//! vouch for, as a proxy in front of a daemon has.

mod conn;

use std::fmt;
use std::io;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::aws_lc_rs::{self, kx_group};
use rustls::crypto::{CryptoProvider, verify_tls13_signature};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{
    AlertDescription, CertificateError, DigitallySignedStruct, DistinguishedName, Error,
    SignatureScheme,
};
use tokio::net::TcpStream;
use tokio_rustls::{TlsAcceptor, TlsConnector};

pub use conn::{Conn, ReadHalf, WriteHalf};

/// The first byte of a TLS connection: a handshake record. No HTTP request
/// starts with it, so one port can serve both.
const HANDSHAKE_RECORD: u8 = 0x16;

const PIN_PREFIX: &str = "sha256-";

/// A daemon's certificate, by its SHA-256.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Pin([u8; 32]);

impl Pin {
    fn of(certificate: &CertificateDer<'_>) -> Self {
        let digest = ::aws_lc_rs::digest::digest(&::aws_lc_rs::digest::SHA256, certificate);
        Self(digest.as_ref().try_into().expect("SHA-256 is 32 bytes"))
    }
}

impl fmt::Display for Pin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(PIN_PREFIX)?;
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

impl fmt::Debug for Pin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl FromStr for Pin {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let wrong = || format!("a pin is {PIN_PREFIX} and 64 hex digits");
        let hex = text.strip_prefix(PIN_PREFIX).ok_or_else(wrong)?;
        // Before slicing by byte below.
        if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(wrong());
        }
        let mut pin = [0; 32];
        for (i, byte) in pin.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).map_err(|_| wrong())?;
        }
        Ok(Self(pin))
    }
}

/// The strongest exchange first. The second is for proxies and browsers,
/// few of which have the first.
fn provider() -> Arc<CryptoProvider> {
    Arc::new(CryptoProvider {
        kx_groups: vec![kx_group::SECP384R1MLKEM1024, kx_group::X25519MLKEM768],
        ..aws_lc_rs::default_provider()
    })
}

/// A daemon's own certificate and key, and what it accepts TLS with.
#[derive(Clone)]
pub struct Identity {
    pin: Pin,
    acceptor: TlsAcceptor,
}

impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Identity")
            .field("pin", &self.pin)
            .finish_non_exhaustive()
    }
}

impl Identity {
    /// A new identity, as PEM: the certificate, then its private key.
    pub fn generate() -> io::Result<String> {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ML_DSA_87).map_err(io::Error::other)?;
        // The name is never checked: clients know the certificate by its pin.
        let certificate = rcgen::CertificateParams::new(vec!["burrow.invalid".into()])
            .and_then(|params| params.self_signed(&key))
            .map_err(io::Error::other)?;
        Ok(certificate.pem() + &key.serialize_pem())
    }

    pub fn from_pem(pem: &str) -> io::Result<Self> {
        // Never with the cause: a PEM error quotes the line it stopped at,
        // which in a damaged file can be the private key.
        let invalid = || {
            let why = format!("{FILE} does not hold a certificate and its key");
            io::Error::new(io::ErrorKind::InvalidData, why)
        };
        let certificate = CertificateDer::from_pem_slice(pem.as_bytes()).map_err(|_| invalid())?;
        let key = PrivateKeyDer::from_pem_slice(pem.as_bytes()).map_err(|_| invalid())?;
        let pin = Pin::of(&certificate);
        let config = rustls::ServerConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(io::Error::other)?
            .with_no_client_auth()
            .with_single_cert(vec![certificate], key)
            .map_err(|_| invalid())?;
        Ok(Self {
            pin,
            acceptor: TlsAcceptor::from(Arc::new(config)),
        })
    }

    /// The identity kept in `dir`, made on first run: clients hold its pin,
    /// so it stays the same for good. One for this run alone without a `dir`.
    ///
    /// One that cannot be read is an error and is not replaced, as a new one
    /// would lock out every client holding the pin.
    pub fn kept_in(dir: Option<&Path>) -> io::Result<Self> {
        let Some(dir) = dir else {
            return Self::from_pem(&Self::generate()?);
        };
        if let Some(identity) = Self::existing_in(dir)? {
            // One restored from a backup may have come back readable by others.
            restrict(&dir.join(FILE))?;
            return Ok(identity);
        }
        std::fs::create_dir_all(dir)?;
        publish_private(&dir.join(FILE), &Self::generate()?)?;
        // What is there now: another first start may have been quicker.
        Self::existing_in(dir)?.ok_or_else(|| io::ErrorKind::NotFound.into())
    }

    /// The identity in `dir`. `None` when none was made there yet.
    pub fn existing_in(dir: &Path) -> io::Result<Option<Self>> {
        match std::fs::read_to_string(dir.join(FILE)) {
            Ok(pem) => Self::from_pem(&pem).map(Some),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    pub fn pin(&self) -> Pin {
        self.pin
    }
}

/// The identity's file: its certificate and its private key.
const FILE: &str = "tls-identity.pem";

/// Puts a file holding `text` at `path`, whole and readable by the user
/// alone from the first byte, unless one is there already.
fn publish_private(path: &Path, text: &str) -> io::Result<()> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let temporary = path.with_extension(format!("{}.{n}.new", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = (|| {
        // One left by a crash may be a link to an identity kept elsewhere since:
        // it is let go, not written over.
        match std::fs::remove_file(&temporary) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
            _ => {}
        }
        let mut file = options.open(&temporary)?;
        restrict(&temporary)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        // A link and not a rename, which would replace one already there.
        match std::fs::hard_link(&temporary, path) {
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            // A file system without links.
            Err(_) if !path.exists() => std::fs::rename(&temporary, path),
            done => done,
        }
    })();
    let _ = std::fs::remove_file(&temporary);
    written?;
    // Clients are given the pin at once: the key must outlast a power cut.
    #[cfg(unix)]
    if let Some(dir) = path.parent() {
        std::fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

/// Mode 0600 on Unix; nothing on Windows.
fn restrict(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

/// Takes connections for a port that serves both plain text and TLS.
///
/// Handshakes have a thread of their own. Anyone who reaches the port can
/// start one, and each costs a post-quantum key exchange and a signature: a
/// flood of them may fill that thread and hold up new connections, but not
/// the sessions already open.
pub struct Server {
    identity: Identity,
    handshakes: Option<tokio::runtime::Runtime>,
}

impl Server {
    pub fn new(identity: Identity) -> io::Result<Self> {
        let handshakes = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("tls-handshakes")
            .build()?;
        Ok(Self {
            identity,
            handshakes: Some(handshakes),
        })
    }

    pub fn pin(&self) -> Pin {
        self.identity.pin
    }

    /// `stream`, over TLS if that is how the peer starts. The caller bounds
    /// how long it may take.
    pub async fn accept(&self, stream: TcpStream) -> io::Result<Conn> {
        if !starts_tls(&stream).await? {
            return Ok(Conn::Plain(stream));
        }
        let runtime = self.handshakes.as_ref().expect("only taken on drop");
        let handshake = self.identity.acceptor.accept(stream);
        // A set, as dropping it stops the handshake: the caller's timeout does.
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn_on(handshake, runtime.handle());
        let done = tasks.join_next().await.expect("one was spawned");
        let stream = done.map_err(io::Error::other)??;
        Ok(Conn::Tls(Box::new(stream.into())))
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        // Dropping a runtime waits for its threads, which tokio forbids here.
        if let Some(runtime) = self.handshakes.take() {
            runtime.shutdown_background();
        }
    }
}

/// Whether the peer is starting TLS. Waits for its first byte and leaves it
/// to be read.
async fn starts_tls(stream: &TcpStream) -> io::Result<bool> {
    let mut first = [0];
    let read = stream.peek(&mut first).await?;
    Ok(read == 1 && first[0] == HANDSHAKE_RECORD)
}

/// Starts TLS on `stream` to `host`, which must hold the certificate `pin`
/// names or, without one, a certificate for `host` from a web authority.
pub async fn connect(host: &str, pin: Option<Pin>, stream: TcpStream) -> io::Result<Conn> {
    let name = ServerName::try_from(host.to_string())
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
    let provider = provider();
    let config = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(io::Error::other)?;
    let config = match pin {
        Some(pin) => config
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Pinned { pin, provider }))
            .with_no_client_auth(),
        None => config
            .with_root_certificates(rustls::RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            })
            .with_no_client_auth(),
    };
    let stream = TlsConnector::from(Arc::new(config)).connect(name, stream);
    let stream = stream.await.map_err(explained)?;
    Ok(Conn::Tls(Box::new(stream.into())))
}

/// The failures a person can act on, in words that say how.
fn explained(err: io::Error) -> io::Error {
    let cause = err.get_ref().and_then(|err| err.downcast_ref::<Error>());
    let said = match cause {
        Some(Error::InvalidCertificate(CertificateError::ApplicationVerificationFailure)) => {
            "its certificate is not the one pinned: its identity was replaced, or \
             something else is answering at this address"
        }
        Some(Error::InvalidCertificate(CertificateError::UnknownIssuer)) => {
            "no web authority vouches for its certificate: one it made itself needs its pin in the \
             address (`burrow pin` or `reef --pin` prints it)"
        }
        Some(Error::AlertReceived(AlertDescription::HandshakeFailure)) => {
            "it refused the TLS handshake, as one without TLS 1.3 and a post-quantum key exchange \
             does"
        }
        _ => return err,
    };
    io::Error::new(err.kind(), said)
}

/// Takes the one certificate `pin` names, whatever its name or dates say.
#[derive(Debug)]
struct Pinned {
    pin: Pin,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        certificate: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        if Pin::of(certificate) == self.pin {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(CertificateError::ApplicationVerificationFailure.into())
        }
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _certificate: &CertificateDer<'_>,
        _signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(Error::General("TLS 1.2 is not offered".into()))
    }

    // The pin alone proves nothing, as anyone can send a copy of the
    // certificate: this proves the server holds its key.
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(
            message,
            certificate,
            signature,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ML_DSA_87]
    }

    fn root_hint_subjects(&self) -> Option<&[DistinguishedName]> {
        None
    }
}

#[cfg(test)]
mod tests {
    use rustls::NamedGroup;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    fn identity() -> Identity {
        Identity::from_pem(&Identity::generate().unwrap()).unwrap()
    }

    /// Serves one connection as `identity`, echoing four bytes, and gives
    /// back how the handshake went.
    async fn serve(
        identity: Identity,
    ) -> (
        std::net::SocketAddr,
        tokio::task::JoinHandle<io::Result<()>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let served = tokio::spawn(async move {
            let (stream, _) = listener.accept().await?;
            let mut stream = Server::new(identity)?.accept(stream).await?;
            assert!(matches!(stream, Conn::Tls(_)));
            let mut bytes = [0; 4];
            stream.read_exact(&mut bytes).await?;
            stream.write_all(&bytes).await?;
            stream.flush().await
        });
        (address, served)
    }

    #[tokio::test]
    async fn a_pinned_connection_is_post_quantum_in_its_exchange_and_its_signature() {
        let identity = identity();
        let pin = identity.pin();
        let (address, served) = serve(identity).await;
        let stream = TcpStream::connect(address).await.unwrap();
        let mut stream = connect("127.0.0.1", Some(pin), stream).await.unwrap();
        let Conn::Tls(tls) = &stream else {
            panic!("not over TLS");
        };
        let session = tls.get_ref().1;
        assert_eq!(
            session.protocol_version(),
            Some(rustls::ProtocolVersion::TLSv1_3)
        );
        assert_eq!(
            session.negotiated_key_exchange_group().unwrap().name(),
            NamedGroup::secp384r1MLKEM1024
        );
        stream.write_all(b"ping").await.unwrap();
        stream.flush().await.unwrap();
        let mut bytes = [0; 4];
        stream.read_exact(&mut bytes).await.unwrap();
        assert_eq!(&bytes, b"ping");
        served.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn another_certificate_is_refused_before_anything_is_sent() {
        let (address, served) = serve(identity()).await;
        let stream = TcpStream::connect(address).await.unwrap();
        let err = connect("127.0.0.1", Some(identity().pin()), stream)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not the one pinned"), "{err}");
        assert!(served.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn a_burrow_s_own_certificate_needs_its_pin() {
        let (address, _served) = serve(identity()).await;
        let stream = TcpStream::connect(address).await.unwrap();
        assert!(connect("127.0.0.1", None, stream).await.is_err());
    }

    /// A copy of the pinned certificate, served with another key.
    #[tokio::test]
    async fn the_pinned_certificate_without_its_key_is_refused() {
        #[derive(Debug)]
        struct Stolen(Arc<rustls::sign::CertifiedKey>);
        impl rustls::server::ResolvesServerCert for Stolen {
            fn resolve(
                &self,
                _hello: rustls::server::ClientHello<'_>,
            ) -> Option<Arc<rustls::sign::CertifiedKey>> {
                Some(self.0.clone())
            }
        }
        let theirs = Identity::generate().unwrap();
        let mine = Identity::generate().unwrap();
        let certificate = CertificateDer::from_pem_slice(theirs.as_bytes()).unwrap();
        let key = PrivateKeyDer::from_pem_slice(mine.as_bytes()).unwrap();
        let key = aws_lc_rs::sign::any_supported_type(&key).unwrap();
        let stolen = rustls::sign::CertifiedKey::new(vec![certificate.clone()], key);
        let config = rustls::ServerConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(Stolen(Arc::new(stolen))));
        let (address, _served) = serve(Identity {
            pin: Pin::of(&certificate),
            acceptor: TlsAcceptor::from(Arc::new(config)),
        })
        .await;
        let stream = TcpStream::connect(address).await.unwrap();
        assert!(
            connect("127.0.0.1", Some(Pin::of(&certificate)), stream)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_client_with_only_a_classical_exchange_is_refused() {
        let identity = identity();
        let pin = identity.pin();
        let (address, served) = serve(identity).await;
        let classical = Arc::new(CryptoProvider {
            kx_groups: vec![kx_group::X25519, kx_group::SECP384R1],
            ..aws_lc_rs::default_provider()
        });
        let config = rustls::ClientConfig::builder_with_provider(classical.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Pinned {
                pin,
                provider: classical,
            }))
            .with_no_client_auth();
        let stream = TcpStream::connect(address).await.unwrap();
        let name = ServerName::try_from("127.0.0.1").unwrap();
        let connected = TlsConnector::from(Arc::new(config))
            .connect(name, stream)
            .await;
        assert!(connected.is_err());
        assert!(served.await.unwrap().is_err());
    }

    #[test]
    fn a_damaged_identity_never_shows_its_key() {
        let pem = Identity::generate().unwrap().replace('\r', "");
        let key: String = (pem.split("PRIVATE KEY-----").nth(1).unwrap().lines())
            .filter(|line| !line.starts_with('-'))
            .collect();
        let start = &key[..key.len().min(40)];
        // A PEM error quotes bytes as numbers as well as text.
        let mut refused = 0;
        let numbers: Vec<String> = start.bytes().take(8).map(|b| b.to_string()).collect();
        for damaged in [
            pem.replace('\n', ""),
            pem.replace("PRIVATE KEY-----\n", "PRIVATE KEY-----"),
            pem.replace("-----END", "---END"),
            pem[..pem.len() / 2].to_string(),
        ] {
            let Err(err) = Identity::from_pem(&damaged) else {
                continue;
            };
            refused += 1;
            for said in [err.to_string(), format!("{err:?}"), format!("{err:#?}")] {
                assert!(!said.contains(start), "{said}");
                assert!(!said.contains(&numbers.join(", ")), "{said}");
            }
        }
        assert!(refused >= 2, "only {refused} were refused");
    }

    #[test]
    fn first_starts_at_once_agree_on_one_identity() {
        let dir = std::env::temp_dir().join(format!("burrow-tls-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pins: Vec<Pin> = std::thread::scope(|scope| {
            let starts: Vec<_> = (0..8)
                .map(|_| scope.spawn(|| Identity::kept_in(Some(&dir)).unwrap().pin()))
                .collect();
            (starts.into_iter()).map(|s| s.join().unwrap()).collect()
        });
        assert!(pins.iter().all(|pin| *pin == pins[0]), "{pins:?}");
        let left: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
        assert_eq!(left.len(), 1, "{left:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A start that died after linking leaves its temporary file tied to the
    /// identity, which may be a backup by the next start.
    #[test]
    fn a_crash_s_leftover_file_is_not_written_through() {
        let dir = std::env::temp_dir().join(format!("burrow-tls-left-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let first = Identity::kept_in(Some(&dir)).unwrap().pin();
        let backup = dir.join("backup.pem");
        std::fs::rename(dir.join(FILE), &backup).unwrap();
        for n in 0..64 {
            let left = format!("tls-identity.{}.{n}.new", std::process::id());
            std::fs::hard_link(&backup, dir.join(left)).unwrap();
        }
        let second = Identity::kept_in(Some(&dir)).unwrap().pin();
        assert_ne!(first, second);
        let kept = Identity::from_pem(&std::fs::read_to_string(&backup).unwrap()).unwrap();
        assert_eq!(kept.pin(), first);
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn a_pin_reads_back_and_a_wrong_one_is_refused() {
        let pin = identity().pin();
        assert_eq!(pin.to_string().parse(), Ok(pin));
        for wrong in [
            "",
            "sha256-",
            "sha256-00",
            &"0".repeat(64),
            &format!("sha256-{}", "é".repeat(32)),
        ] {
            assert!(wrong.parse::<Pin>().is_err(), "{wrong}");
        }
    }
}
