//! Integration test: a fake quiclime relay on localhost speaking the real
//! wire protocol (varint-JSON control stream, one bidi stream per guest),
//! and a client side mirroring session.rs bridging guest bytes to a local
//! TCP echo server. Validates framing and byte-for-byte proxying offline.

#[path = "../src/proto.rs"]
mod proto;

use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn server_config() -> quinn::ServerConfig {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let cert_der = cert.cert.der().clone();
    let key_der = rustls::pki_types::PrivateKeyDer::try_from(cert.signing_key.serialize_der())
        .unwrap();
    let mut crypto = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der)
        .unwrap();
    crypto.alpn_protocols = vec![proto::ALPN.to_vec()];
    let quic_crypto = quinn::crypto::rustls::QuicServerConfig::try_from(crypto).unwrap();
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(quic_crypto));
    let mut transport = quinn::TransportConfig::default();
    transport.max_concurrent_bidi_streams(512u32.into());
    config.transport_config(Arc::new(transport));
    config
}

#[derive(Debug)]
struct SkipVerify;
impl rustls::client::danger::ServerCertVerifier for SkipVerify {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }
    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn client_config() -> quinn::ClientConfig {
    let mut crypto = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(SkipVerify))
        .with_no_client_auth();
    crypto.alpn_protocols = vec![proto::ALPN.to_vec()];
    let quic_crypto = quinn::crypto::rustls::QuicClientConfig::try_from(crypto).unwrap();
    let mut config = quinn::ClientConfig::new(Arc::new(quic_crypto));
    let mut transport = quinn::TransportConfig::default();
    transport.max_concurrent_bidi_streams(512u32.into());
    config.transport_config(Arc::new(transport));
    config
}

async fn read_frame(recv: &mut quinn::RecvStream) -> String {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    // varint length, byte at a time like the real relay's framing
    let len = loop {
        recv.read_exact(&mut byte).await.unwrap();
        buf.push(byte[0]);
        if let Some((len, _)) = proto::decode_varint(&buf) {
            break len as usize;
        }
    };
    let mut json = vec![0u8; len];
    recv.read_exact(&mut json).await.unwrap();
    String::from_utf8(json).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs UDP loopback, which the build VM forbids (EPERM on UDP send); run on a normal machine"]
async fn fake_relay_assigns_domain_and_bridges_guest() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    // Local "Minecraft server": TCP echo.
    let echo = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let echo_port = echo.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (mut sock, _) = echo.accept().await.unwrap();
            tokio::spawn(async move {
                let (mut r, mut w) = sock.split();
                let _ = tokio::io::copy(&mut r, &mut w).await;
            });
        }
    });

    // Fake relay.
    let relay = quinn::Endpoint::server(server_config(), "127.0.0.1:0".parse().unwrap()).unwrap();
    let relay_addr = relay.local_addr().unwrap();
    tokio::spawn(async move {
        let connection = relay.accept().await.unwrap().await.unwrap();
        let (mut send_ctl, mut recv_ctl) = connection.accept_bi().await.unwrap();
        // probe_capabilities -> unknown_message (old relay behaviour)
        let probe = read_frame(&mut recv_ctl).await;
        assert!(probe.contains("probe_capabilities"), "{probe}");
        send_ctl
            .write_all(&proto::frame(r#"{"kind":"unknown_message"}"#))
            .await
            .unwrap();
        // request_domain_assignment -> domain
        let request = read_frame(&mut recv_ctl).await;
        assert!(request.contains("request_domain_assignment"), "{request}");
        send_ctl
            .write_all(&proto::frame(
                r#"{"kind":"domain_assignment_complete","domain":"test-fox.e4mc.link"}"#,
            ))
            .await
            .unwrap();
        // One guest: open a stream and relay bytes both ways.
        let (mut send, mut recv) = connection.open_bi().await.unwrap();
        send.write_all(b"guest-hello").await.unwrap();
        let mut echoed = [0u8; 11];
        recv.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"guest-hello");
        send.finish().unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    });

    // Client side, mirroring session.rs.
    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    endpoint.set_default_client_config(client_config());
    let connection = endpoint
        .connect(relay_addr, "localhost")
        .unwrap()
        .await
        .unwrap();
    eprintln!("connected, stats: {:?}", connection.stats());
    let (mut send_ctl, mut recv_ctl) = tokio::time::timeout(std::time::Duration::from_secs(5), connection.open_bi()).await.expect("open_bi timeout").unwrap();
    send_ctl.write_all(&proto::probe_capabilities()).await.unwrap();
    send_ctl
        .write_all(&proto::request_domain_assignment())
        .await
        .unwrap();
    let first = proto::parse_control_message(&read_frame(&mut recv_ctl).await);
    assert_eq!(first, proto::ControlMessage::UnknownMessage);
    let second = proto::parse_control_message(&read_frame(&mut recv_ctl).await);
    assert_eq!(
        second,
        proto::ControlMessage::DomainAssignmentComplete {
            domain: "test-fox.e4mc.link".into()
        }
    );

    // Accept the guest stream and bridge to the echo server.
    let (mut send, mut recv) = connection.accept_bi().await.unwrap();
    let mut tcp = tokio::net::TcpStream::connect(("127.0.0.1", echo_port))
        .await
        .unwrap();
    let (mut tcp_read, mut tcp_write) = tcp.split();
    let up = async {
        tokio::io::copy(&mut recv, &mut tcp_write).await.unwrap();
        tcp_write.shutdown().await.unwrap();
    };
    let down = async {
        tokio::io::copy(&mut tcp_read, &mut send).await.unwrap();
        let _ = send.finish();
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(up, down);
    })
    .await
    .expect("guest bridge timed out");
}
