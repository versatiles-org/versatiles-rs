//! Reading bytes at an offset, without a shared cursor.

use std::{fs::File, io};

/// A source of bytes that can be read at any offset, from several threads at once.
pub trait ReadAt: Send + Sync {
	/// The number of bytes in the source.
	fn size(&self) -> io::Result<u64>;

	/// Fills `buffer` with the bytes from `offset` on, or fails if there are not enough.
	fn read_exact_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<()>;
}

impl ReadAt for File {
	fn size(&self) -> io::Result<u64> {
		Ok(self.metadata()?.len())
	}

	#[cfg(unix)]
	fn read_exact_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<()> {
		std::os::unix::fs::FileExt::read_exact_at(self, buffer, offset)
	}

	#[cfg(windows)]
	fn read_exact_at(&self, mut buffer: &mut [u8], mut offset: u64) -> io::Result<()> {
		while !buffer.is_empty() {
			match std::os::windows::fs::FileExt::seek_read(self, buffer, offset) {
				Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
				Ok(n) => {
					buffer = &mut buffer[n..];
					offset += n as u64;
				}
				Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
				Err(error) => return Err(error),
			}
		}
		Ok(())
	}
}

impl ReadAt for Vec<u8> {
	fn size(&self) -> io::Result<u64> {
		Ok(self.len() as u64)
	}

	fn read_exact_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<()> {
		let bytes = usize::try_from(offset)
			.ok()
			.and_then(|start| self.get(start..)?.get(..buffer.len()))
			.ok_or(io::ErrorKind::UnexpectedEof)?;
		buffer.copy_from_slice(bytes);
		Ok(())
	}
}
