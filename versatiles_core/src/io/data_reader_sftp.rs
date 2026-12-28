use std::{path::Path, sync::Arc};

use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use reqwest::Url;

use super::{
	DataReaderTrait, FileVersion,
	network_reader::{NetworkReader, RETRIES_BEFORE_SPLIT, RequestLimit, SmallerRangeWontHelp},
	sftp_pool, sftp_utils,
};
use crate::{Blob, ByteRange};

/// A struct that provides reading capabilities from a remote file via SFTP.
///
/// The SSH connection is not owned by the reader: it is borrowed from a
/// per-server connection pool, so many readers of the same server share a
/// small, fixed number of connections instead of opening one each.
pub struct DataReaderSftp {
	/// The URL as given, credentials included; only for [`DataReaderTrait::url`].
	url: Url,
	connection: Arc<sftp_pool::Connection>,
	file_id: u64,
	size: u64,
	name: String,
	request_limit: RequestLimit,
}

impl std::fmt::Debug for DataReaderSftp {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("DataReaderSftp").field("name", &self.name).finish()
	}
}

impl DataReaderSftp {
	/// Opens a remote file for reading via SFTP with an optional identity file.
	///
	/// The underlying SSH connection is taken from the shared per-server
	/// connection pool; opening many files from the same server reuses a
	/// bounded set of connections rather than opening one per file.
	pub async fn open(url: &Url, identity_file: Option<&Path>) -> Result<DataReaderSftp> {
		let name = sftp_utils::display_name(url);
		let connection = sftp_pool::acquire(url, identity_file).await?;
		let path = sftp_utils::remote_path(url);
		let (file_id, size) = connection
			.register(&path)
			.await
			.with_context(|| format!("failed to open '{name}'"))?;

		Ok(DataReaderSftp {
			url: url.clone(),
			connection,
			file_id,
			size,
			name,
			request_limit: RequestLimit::default(),
		})
	}
}

impl Drop for DataReaderSftp {
	fn drop(&mut self) {
		// Release the file handle back to the pooled connection so it is not
		// re-opened on future reconnects. The connection itself stays pooled.
		//
		// `unregister` needs the connection lock and `Drop` cannot await, so the
		// release is spawned onto the ambient runtime and allowed to finish on its
		// own. Losing it would only mean the handle is reopened on the next
		// reconnect, so there is nothing to wait for — which is also why a reader
		// dropped outside any runtime just logs and moves on.
		let connection = Arc::clone(&self.connection);
		let file_id = self.file_id;
		match tokio::runtime::Handle::try_current() {
			Ok(handle) => drop(handle.spawn(async move { connection.unregister(file_id).await })),
			Err(e) => log::debug!("SFTP reader dropped outside a runtime, file handle {file_id} stays registered: {e}"),
		}
	}
}

impl DataReaderSftp {
	/// Single-range read with retry/backoff/reconnect.
	async fn try_read_range_impl(&self, range: &ByteRange) -> Result<Blob> {
		let policy = super::retry::policy();
		let max_retries = policy.max_retries;
		// Only failed reads count towards splitting the range. A server that
		// can't be reached doesn't know its size.
		let max_failed_reads = if self.request_limit.is_probe(range.length) {
			max_retries.min(RETRIES_BEFORE_SPLIT)
		} else {
			max_retries
		};
		let mut failed_reads: u32 = 0;
		let total_attempts = max_retries.saturating_add(1);
		let name = &self.name;
		let len = range.length;
		// Generation observed for the most recent read attempt. Passed to
		// `reconnect` so that sibling readers sharing this pooled connection
		// do not each reconnect the same dropped session.
		let mut generation = self.connection.generation().await;

		for attempt in 0..=max_retries {
			let attempt_label = format!("attempt {}/{total_attempts}", attempt.saturating_add(1));

			if let Some(retry) = attempt.checked_sub(1) {
				let backoff = policy.backoff(retry);
				log::warn!("SFTP read {range} from '{name}': retrying ({attempt_label}, waiting {backoff:?})");
				tokio::time::sleep(backoff).await;

				if let Err(e) = self.connection.reconnect(generation).await {
					log::warn!("SFTP read {range} from '{name}': reconnect failed ({attempt_label}): {e}");
					if attempt >= max_retries {
						return Err(e).with_context(|| {
							format!(
								"could not read {range} ({len} bytes) from '{name}': reconnect failed — gave up after {total_attempts} attempts"
							)
						})
						.context(SmallerRangeWontHelp);
					}
					continue;
				}
			}

			generation = self.connection.generation().await;
			match self.connection.read_range(self.file_id, range).await {
				Ok(blob) => return Ok(blob),
				// The file was replaced, and stays so.
				Err(e) if e.is::<SmallerRangeWontHelp>() => {
					return Err(e.context(format!("could not read {range} from '{name}'")));
				}
				Err(e) if attempt < max_retries && failed_reads < max_failed_reads => {
					failed_reads = failed_reads.saturating_add(1);
					log::warn!("SFTP read {range} from '{name}': {e} ({attempt_label}), will retry");
				}
				Err(e) => {
					let attempts = attempt.saturating_add(1);
					let error = e.context(format!(
						"could not read {range} ({len} bytes) from '{name}' — gave up after {attempts} attempts"
					));
					return Err(if self.request_limit.may_be_too_large(len) {
						error
					} else {
						error.context(SmallerRangeWontHelp)
					});
				}
			}
		}

		bail!("SFTP read retry loop exited without returning — MAX_RETRIES invariant violated")
	}
}

#[async_trait]
impl NetworkReader for DataReaderSftp {
	/// Reads the range in one call, so it is reported once it has all arrived.
	async fn try_read_range(&self, range: &ByteRange, on_bytes: &(dyn Fn(u64) + Sync)) -> Result<Blob> {
		let blob = self.try_read_range_impl(range).await?;
		on_bytes(blob.len());
		Ok(blob)
	}

	fn request_limit(&self) -> &RequestLimit {
		&self.request_limit
	}
}

#[async_trait]
impl DataReaderTrait for DataReaderSftp {
	async fn read_range(&self, range: &ByteRange) -> Result<Blob> {
		// Checked before anything is allocated or requested: the range comes
		// from the file's own index, and a crafted one would otherwise allocate
		// its full length — and be retried — before the read fails.
		let end = range
			.offset
			.checked_add(range.length)
			.context("range offset + length overflows u64")?;
		ensure!(
			end <= self.size,
			"range {range} is outside file '{}', which is {} bytes long",
			self.name,
			self.size
		);
		self.network_read_range(range, &|_| {}).await
	}

	async fn read_all(&self) -> Result<Blob> {
		self.read_range(&ByteRange::new(0, self.size)).await
	}

	fn name(&self) -> &str {
		&self.name
	}

	fn url(&self) -> Option<&Url> {
		Some(&self.url)
	}

	async fn file_version(&self) -> Result<Option<FileVersion>> {
		let path = sftp_utils::remote_path(&self.url);
		self.connection.file_version(&path).await.map(Some)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test(flavor = "current_thread")]
	async fn test_open_unreachable_host() {
		let url = Url::parse("sftp://192.0.2.1:22222/path/file.versatiles").unwrap();
		assert!(DataReaderSftp::open(&url, None).await.is_err());
	}

	#[tokio::test(flavor = "current_thread")]
	async fn test_open_with_identity_file_unreachable() {
		let url = Url::parse("sftp://192.0.2.1:22222/path/file.versatiles").unwrap();
		assert!(
			DataReaderSftp::open(&url, Some(Path::new("/nonexistent/key")))
				.await
				.is_err()
		);
	}

	#[cfg(feature = "sftp")]
	mod sftp_server_tests {
		use super::*;
		use crate::{ByteRange, io::test_sftp_server::TestSftpServer};

		#[tokio::test(flavor = "current_thread")]
		#[serial_test::serial]
		async fn read_all_returns_correct_bytes() {
			let server = TestSftpServer::start().await;
			let data: Vec<u8> = (0u8..100).collect();
			server.write_file("/test.bin", &data).await;
			let url = server.url("/test.bin");
			let reader = DataReaderSftp::open(&url, None).await.unwrap();
			let result = reader.read_all().await.unwrap();
			assert_eq!(result.as_slice(), data.as_slice());
		}

		/// It is asked of the path, not of the open handle, which on a real
		/// server goes on reading the old file.
		#[tokio::test(flavor = "current_thread")]
		#[serial_test::serial]
		async fn the_version_changes_with_the_file() {
			let server = TestSftpServer::start().await;
			server.write_file("/test.bin", &[1; 100]).await;
			let reader = DataReaderSftp::open(&server.url("/test.bin"), None).await.unwrap();
			let first = reader.file_version().await.unwrap().unwrap();
			let same = reader.file_version().await.unwrap().unwrap();
			assert_eq!(first.change_to(&same), None);

			server.write_file("/test.bin", &[1; 120]).await;
			let later = reader.file_version().await.unwrap().unwrap();
			assert_eq!(
				first.change_to(&later).as_deref(),
				Some("its size was 100 and is now 120")
			);
		}

		/// #360: a reconnect opens the file at the same path again, which can be
		/// another one by then. Reading on would mix both versions.
		#[tokio::test(flavor = "current_thread")]
		#[serial_test::serial]
		async fn a_file_replaced_before_a_reconnect_is_refused() {
			async fn reconnect(reader: &DataReaderSftp) {
				let generation = reader.connection.generation().await;
				reader.connection.reconnect(generation).await.unwrap();
			}
			let range = ByteRange::new(20, 30);
			let server = TestSftpServer::start().await;
			server.write_file("/test.bin", &[1; 100]).await;
			server.write_file("/other.bin", &[3; 100]).await;
			let reader = DataReaderSftp::open(&server.url("/test.bin"), None).await.unwrap();
			let other = DataReaderSftp::open(&server.url("/other.bin"), None).await.unwrap();
			reconnect(&reader).await;
			assert_eq!(reader.read_range(&range).await.unwrap().as_slice(), [1; 30]);

			server.write_file("/test.bin", &[2; 120]).await;
			// The second reconnect must not take the new file for the first one.
			for _ in 0..2 {
				reconnect(&reader).await;
				let generation = reader.connection.generation().await;
				let error = format!("{:#}", reader.read_range(&range).await.unwrap_err());
				assert!(
					error.contains("the file was replaced since it was opened (its size was 100 and is now 120)"),
					"got: {error}"
				);
				assert!(error.contains("test.bin"), "got: {error}");
				// Every retry reconnects first.
				assert_eq!(reader.connection.generation().await, generation, "it was retried");
			}
			// The other files of the connection are not affected.
			assert_eq!(other.read_range(&range).await.unwrap().as_slice(), [3; 30]);

			let reopened = DataReaderSftp::open(&server.url("/test.bin"), None).await.unwrap();
			assert_eq!(reopened.read_range(&range).await.unwrap().as_slice(), [2; 30]);
		}

		#[tokio::test(flavor = "current_thread")]
		#[serial_test::serial]
		async fn read_range_returns_slice() {
			let server = TestSftpServer::start().await;
			let data: Vec<u8> = (0u8..100).collect();
			server.write_file("/test.bin", &data).await;
			let url = server.url("/test.bin");
			let reader = DataReaderSftp::open(&url, None).await.unwrap();
			let result = reader.read_range(&ByteRange::new(20, 30)).await.unwrap();
			assert_eq!(result.as_slice(), &data[20..50]);
		}

		#[tokio::test(flavor = "current_thread")]
		#[serial_test::serial]
		async fn read_range_at_eof() {
			let server = TestSftpServer::start().await;
			server.write_file("/test.bin", b"hello").await;
			let url = server.url("/test.bin");
			let reader = DataReaderSftp::open(&url, None).await.unwrap();
			let result = reader.read_range(&ByteRange::new(5, 0)).await.unwrap();
			assert!(result.is_empty());
		}

		/// A range past the end is refused before its length is allocated, as
		/// the file and HTTP readers do; a crafted index could otherwise ask
		/// for terabytes.
		#[tokio::test(flavor = "current_thread")]
		#[serial_test::serial]
		async fn read_range_past_eof_is_refused() {
			let server = TestSftpServer::start().await;
			server.write_file("/test.bin", b"hello").await;
			let url = server.url("/test.bin");
			let reader = DataReaderSftp::open(&url, None).await.unwrap();

			let error = reader.read_range(&ByteRange::new(0, 1 << 40)).await.unwrap_err();
			assert!(format!("{error:#}").contains("is outside file"), "{error:#}");
			assert!(reader.read_range(&ByteRange::new(4, 2)).await.is_err());
			assert!(reader.read_range(&ByteRange::new(u64::MAX, 1)).await.is_err());
			assert_eq!(reader.read_range(&ByteRange::new(4, 1)).await.unwrap().as_slice(), b"o");
		}

		#[tokio::test(flavor = "current_thread")]
		#[serial_test::serial]
		async fn read_retry_after_disconnect() {
			let server = TestSftpServer::start().await;
			let data: Vec<u8> = (0u8..50).collect();
			server.write_file("/test.bin", &data).await;
			let url = server.url("/test.bin");
			let reader = DataReaderSftp::open(&url, None).await.unwrap();
			server.schedule_disconnect();
			let result = reader.read_range(&ByteRange::new(0, 50)).await.unwrap();
			assert_eq!(result.as_slice(), data.as_slice());
		}

		/// If the server can't be reached again, the read fails after its
		/// retries, instead of trying each half of the range as often.
		#[tokio::test(flavor = "current_thread")]
		#[serial_test::serial]
		async fn an_unreachable_server_is_not_asked_for_smaller_ranges() {
			let server = TestSftpServer::start().await;
			server.write_file("/test.bin", &vec![7; 200_000]).await;
			let reader = DataReaderSftp::open(&server.url("/test.bin"), None).await.unwrap();
			server.schedule_disconnect();
			drop(server);

			let error = reader.read_range(&ByteRange::new(0, 200_000)).await.unwrap_err();
			let message = format!("{error:#}");
			assert!(message.contains("(200000 bytes)"), "{message}");
			assert_eq!(reader.request_limit.max(), u64::MAX);
		}

		#[tokio::test(flavor = "current_thread")]
		#[serial_test::serial]
		async fn open_nonexistent_file_errors() {
			let server = TestSftpServer::start().await;
			let url = server.url("/nonexistent.bin");
			assert!(DataReaderSftp::open(&url, None).await.is_err());
		}
	}
}
