//! Building HTTP clients that still work on a system without CA certificates.
//!
//! reqwest's rustls backend loads the system's CA certificates when the client
//! is built, not when it first connects. On a system that has none, such as a
//! minimal container or the Nix build sandbox, `build()` fails, and with it
//! every HTTP source, even plain `http://` to localhost. [`build_http_client`]
//! keeps `http://` working there and lets each HTTPS connection fail instead,
//! with an error that says what is missing.

use std::{fmt, sync::Arc};

use anyhow::Result;
use reqwest::{Client, ClientBuilder};
use rustls::{
	ClientConfig, DigitallySignedStruct, Error as TlsError, OtherError, SignatureScheme,
	client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
	crypto::CryptoProvider,
	pki_types::{CertificateDer, ServerName, UnixTime},
};

/// Builds a client from `make`, falling back to one that refuses every HTTPS
/// server if this system has no CA certificates.
///
/// `make` is called a second time for the fallback, because a
/// [`ClientBuilder`] can't be cloned, so it must return the same settings each
/// time. The fallback keeps every setting but the TLS backend.
///
/// With the fallback, plain HTTP works, and an HTTPS connection fails during
/// the handshake with an error saying that the system has no CA certificates.
/// Nothing is trusted that the system doesn't trust.
///
/// # Errors
///
/// If `make` gives a client that can't be built for a reason other than
/// missing CA certificates: then the error is the one from the first attempt.
pub fn build_http_client(make: impl Fn() -> ClientBuilder) -> Result<Client> {
	let error = match make().build() {
		Ok(client) => return Ok(client),
		Err(error) => error,
	};
	// The fallback differs from the first attempt only in skipping the
	// system's certificate store, so if it builds, that store was the problem.
	match make().tls_backend_preconfigured(tls_without_roots()).build() {
		Ok(client) => {
			log::debug!("HTTPS is unavailable, building the HTTP client failed: {error:#}");
			Ok(client)
		}
		Err(_) => Err(error.into()),
	}
}

/// Whether `error`, or an error it was caused by, is a server certificate that
/// wasn't trusted.
///
/// Retrying won't change that answer, so retry loops should give up at once:
/// with the default retry settings they would otherwise retry for half an hour
/// before reporting it. reqwest counts it as a connection error, the same as a
/// refused connection, which is worth retrying.
pub fn is_certificate_error(error: &(dyn std::error::Error + 'static)) -> bool {
	let mut next = Some(error);
	while let Some(error) = next {
		match error.downcast_ref::<TlsError>() {
			Some(TlsError::InvalidCertificate(_)) => return true,
			Some(TlsError::Other(OtherError(inner))) if inner.downcast_ref::<NoCaCertificates>().is_some() => return true,
			_ => {}
		}
		// The TLS error arrives inside an `io::Error`, sometimes inside two.
		// An `io::Error`'s `source()` skips the error it carries, so step into
		// that error instead.
		next = match error.downcast_ref::<std::io::Error>().and_then(std::io::Error::get_ref) {
			Some(inner) => Some(inner),
			None => error.source(),
		};
	}
	false
}

/// A TLS configuration that refuses every server certificate as
/// [`NoCaCertificates`].
fn tls_without_roots() -> ClientConfig {
	// The same provider reqwest picks: the process default if one was
	// installed, else aws-lc-rs.
	let provider = CryptoProvider::get_default()
		.cloned()
		.unwrap_or_else(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider()));
	let verifier = RefuseAll {
		schemes: provider.signature_verification_algorithms.supported_schemes(),
	};
	ClientConfig::builder_with_provider(provider)
		.with_safe_default_protocol_versions()
		.expect("the default provider supports the default protocol versions")
		.dangerous()
		.with_custom_certificate_verifier(Arc::new(verifier))
		.with_no_client_auth()
}

/// Why an HTTPS server can't be verified on this system.
#[derive(Debug)]
struct NoCaCertificates;

impl fmt::Display for NoCaCertificates {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(
			"this system has no CA certificates, so no HTTPS server can be verified; \
			 install them, for example with the ca-certificates package",
		)
	}
}

impl std::error::Error for NoCaCertificates {}

/// A certificate verifier that trusts nothing, for a system with no CA
/// certificates.
#[derive(Debug)]
struct RefuseAll {
	/// The schemes offered in the handshake. rustls needs some to send its
	/// `ClientHello`, though none of them will be checked.
	schemes: Vec<SignatureScheme>,
}

impl RefuseAll {
	fn refuse<T>() -> Result<T, TlsError> {
		// Not `InvalidCertificate`, whose message shows only the `Debug` form
		// of a custom error.
		Err(TlsError::Other(OtherError(Arc::new(NoCaCertificates))))
	}
}

impl ServerCertVerifier for RefuseAll {
	fn verify_server_cert(
		&self,
		_end_entity: &CertificateDer<'_>,
		_intermediates: &[CertificateDer<'_>],
		_server_name: &ServerName<'_>,
		_ocsp_response: &[u8],
		_now: UnixTime,
	) -> Result<ServerCertVerified, TlsError> {
		Self::refuse()
	}

	fn verify_tls12_signature(
		&self,
		_message: &[u8],
		_cert: &CertificateDer<'_>,
		_dss: &DigitallySignedStruct,
	) -> Result<HandshakeSignatureValid, TlsError> {
		Self::refuse()
	}

	fn verify_tls13_signature(
		&self,
		_message: &[u8],
		_cert: &CertificateDer<'_>,
		_dss: &DigitallySignedStruct,
	) -> Result<HandshakeSignatureValid, TlsError> {
		Self::refuse()
	}

	fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
		self.schemes.clone()
	}
}

#[cfg(test)]
mod tests {
	use std::io::{Read, Write};

	use super::*;

	fn plain_builder() -> ClientBuilder {
		Client::builder().user_agent(crate::io::user_agent())
	}

	/// The fallback client, which the tests can't get from
	/// [`build_http_client`] on a system that has CA certificates.
	fn client_without_roots() -> Client {
		plain_builder()
			.tls_backend_preconfigured(tls_without_roots())
			.build()
			.unwrap()
	}

	/// A server on localhost answering one request with `200 ok`.
	fn serve_once() -> u16 {
		let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
		let port = listener.local_addr().unwrap().port();
		std::thread::spawn(move || {
			let (mut stream, _) = listener.accept().unwrap();
			let mut request = [0u8; 4096];
			let _ = stream.read(&mut request);
			let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
		});
		port
	}

	#[tokio::test]
	async fn builds_a_working_client() {
		let port = serve_once();
		let client = build_http_client(plain_builder).unwrap();
		let body = client.get(format!("http://127.0.0.1:{port}/")).send().await.unwrap();
		assert_eq!(body.text().await.unwrap(), "ok");
	}

	#[tokio::test]
	async fn the_fallback_reads_plain_http() {
		let port = serve_once();
		let response = client_without_roots()
			.get(format!("http://127.0.0.1:{port}/"))
			.send()
			.await
			.unwrap();
		assert_eq!(response.text().await.unwrap(), "ok");
	}

	#[test]
	fn the_fallback_refuses_every_certificate_and_says_why() {
		let verifier = RefuseAll { schemes: Vec::new() };
		let error = verifier
			.verify_server_cert(
				&CertificateDer::from(vec![0u8; 4]),
				&[],
				&ServerName::try_from("example.org").unwrap(),
				&[],
				UnixTime::now(),
			)
			.unwrap_err();
		assert_eq!(
			error.to_string(),
			"other error: this system has no CA certificates, so no HTTPS server can be verified; \
			 install them, for example with the ca-certificates package"
		);
	}

	/// An error caused by `source`, as reqwest and hyper wrap one.
	#[derive(Debug)]
	struct Wrapper(std::io::Error);

	impl fmt::Display for Wrapper {
		fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
			f.write_str("error sending request")
		}
	}

	impl std::error::Error for Wrapper {
		fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
			Some(&self.0)
		}
	}

	/// A TLS error as tokio-rustls reports it, inside an `io::Error`.
	fn wrapped(tls: TlsError) -> Wrapper {
		Wrapper(std::io::Error::new(std::io::ErrorKind::InvalidData, tls))
	}

	#[test]
	fn a_refused_certificate_is_a_certificate_error() {
		assert!(is_certificate_error(&wrapped(RefuseAll::refuse::<()>().unwrap_err())));
		assert!(is_certificate_error(&wrapped(TlsError::InvalidCertificate(
			rustls::CertificateError::UnknownIssuer
		))));
		assert!(is_certificate_error(&RefuseAll::refuse::<()>().unwrap_err()));
	}

	#[test]
	fn a_certificate_error_inside_two_io_errors_is_found() {
		let Wrapper(io_error) = wrapped(TlsError::InvalidCertificate(rustls::CertificateError::Expired));
		let twice = Wrapper(std::io::Error::other(io_error));
		assert!(is_certificate_error(&twice));
	}

	#[test]
	fn other_errors_are_not_certificate_errors() {
		let refused = std::io::Error::from(std::io::ErrorKind::ConnectionRefused);
		assert!(!is_certificate_error(&Wrapper(refused)));
		assert!(!is_certificate_error(&wrapped(TlsError::General(
			"peer misbehaved".into()
		))));
		let unrelated = OtherError(Arc::new(std::io::Error::other("not ours")));
		assert!(!is_certificate_error(&wrapped(TlsError::Other(unrelated))));
	}

	#[test]
	fn a_builder_error_unrelated_to_certificates_is_kept() {
		let error = build_http_client(|| Client::builder().user_agent("bad\nagent")).unwrap_err();
		assert!(
			error
				.downcast_ref::<reqwest::Error>()
				.is_some_and(reqwest::Error::is_builder)
		);
	}
}
