//! OVA archive creation.
//!
//! This module handles creating OVA (Open Virtual Appliance) archives,
//! which are TAR files containing OVF descriptors and disk images.
//!
//! # OVA Format
//!
//! An OVA file is a TAR archive containing:
//! 1. An OVF descriptor file (XML)
//! 2. One or more VMDK disk images
//! 3. Optionally, a manifest file (.mf) with SHA256 checksums
//!
//! # Example
//!
//! ```no_run
//! use ovatool_core::ova::OvaWriter;
//! use std::fs::File;
//!
//! let file = File::create("output.ova").unwrap();
//! let mut writer = OvaWriter::new(file).unwrap();
//! writer.add_file("descriptor.ovf", b"<OVF content>").unwrap();
//! writer.add_file("disk.vmdk", b"<VMDK content>").unwrap();
//! writer.finish().unwrap();
//! ```

use sha2::{Digest, Sha256};
use std::io::{self, Seek, SeekFrom, Write};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::{Error, Result};

/// Compute SHA256 hash of data and return as hex string.
pub fn compute_sha256(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    let result = hasher.finalize();
    hex_encode(&result)
}

/// Encode bytes as lowercase hex string.
fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

/// A writer wrapper that computes SHA256 hash while writing.
///
/// This allows computing the hash of data as it streams through,
/// avoiding the need to buffer the entire content in memory.
pub struct Sha256Writer<W: Write> {
    inner: W,
    hasher: Sha256,
    bytes_written: u64,
}

impl<W: Write> Sha256Writer<W> {
    /// Create a new SHA256 writer wrapping the given writer.
    pub fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            bytes_written: 0,
        }
    }

    /// Finish writing and return the inner writer, hex hash, and bytes written.
    pub fn finish(self) -> (W, String, u64) {
        let hash = hex_encode(&self.hasher.finalize());
        (self.inner, hash, self.bytes_written)
    }
}

impl<W: Write> Write for Sha256Writer<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.bytes_written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Encode a TAR size field (12 bytes): USTAR octal up to 8 GiB, GNU
/// base-256 binary above that (11 octal digits cannot express 8 GiB).
fn encode_tar_size(size: u64) -> [u8; 12] {
    let mut field = [0u8; 12];
    if size <= 0o77777777777 {
        let s = format!("{:011o}", size);
        field[..11].copy_from_slice(s.as_bytes());
    } else {
        field[0] = 0x80;
        field[4..12].copy_from_slice(&size.to_be_bytes());
    }
    field
}

/// Recompute and store the TAR checksum: sum of all bytes with the
/// checksum field treated as spaces, written as 6 octal digits + NUL + space.
fn write_tar_checksum(header: &mut [u8; 512]) {
    header[148..156].copy_from_slice(b"        ");
    let checksum: u32 = header.iter().map(|&b| b as u32).sum();
    let s = format!("{:06o}\0 ", checksum);
    header[148..156].copy_from_slice(s.as_bytes());
}

/// Patch the size field of a TAR header in place and refresh its checksum.
fn patch_header_size(header: &mut [u8; 512], size: u64) {
    header[124..136].copy_from_slice(&encode_tar_size(size));
    write_tar_checksum(header);
}

/// Build a USTAR header block with the given name, size, and mtime.
fn build_tar_header(name: &str, size: u64, mtime: u64) -> [u8; 512] {
    let mut header = [0u8; 512];

    // Name at offset 0 (100 bytes, null-terminated)
    let name_bytes = name.as_bytes();
    let name_len = name_bytes.len().min(99);
    header[..name_len].copy_from_slice(&name_bytes[..name_len]);

    // Mode at offset 100 (8 bytes, octal "0000644\0")
    header[100..107].copy_from_slice(b"0000644");
    header[107] = 0;

    // UID at offset 108 (8 bytes, octal "0000000\0")
    header[108..115].copy_from_slice(b"0000000");
    header[115] = 0;

    // GID at offset 116 (8 bytes, octal "0000000\0")
    header[116..123].copy_from_slice(b"0000000");
    header[123] = 0;

    // Size at offset 124 (USTAR octal, GNU base-256 above 8 GiB)
    header[124..136].copy_from_slice(&encode_tar_size(size));

    // Mtime at offset 136 (12 bytes, octal unix timestamp)
    let mtime_str = format!("{:011o}", mtime);
    header[136..147].copy_from_slice(mtime_str.as_bytes());
    header[147] = 0;

    // Checksum placeholder at offset 148 (8 bytes of spaces for calculation)
    header[148..156].copy_from_slice(b"        ");

    // Type flag at offset 156 (1 byte, '0' for regular file)
    header[156] = b'0';

    // Link name at offset 157 (100 bytes, empty for regular files)
    // Already zeros

    // USTAR indicator at offset 257 ("ustar\0" + version "00")
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");

    // User name at offset 265 (32 bytes)
    header[265..269].copy_from_slice(b"root");

    // Group name at offset 297 (32 bytes)
    header[297..301].copy_from_slice(b"root");

    write_tar_checksum(&mut header);

    header
}

/// Create a USTAR TAR header for a regular file.
///
/// # Arguments
///
/// * `name` - The filename (max 100 bytes including null terminator)
/// * `size` - The file size in bytes
///
/// # Returns
///
/// A 512-byte TAR header block.
pub fn create_tar_header(name: &str, size: u64) -> [u8; 512] {
    let mtime = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    build_tar_header(name, size, mtime)
}

/// Create a USTAR TAR header with a specific timestamp (for testing).
pub fn create_tar_header_with_mtime(name: &str, size: u64, mtime: u64) -> [u8; 512] {
    build_tar_header(name, size, mtime)
}

/// Entry tracking file location and hash for manifest generation.
struct ManifestEntry {
    filename: String,
    hash: String,
    /// Archive offset of the file's first data byte.
    data_offset: u64,
    /// File length in bytes.
    len: u64,
}

/// OVA archive writer that creates TAR files with SHA256 manifest.
///
/// Files are written to the TAR archive as they are added. When `finish()`
/// is called, the manifest file is generated and appended, followed by
/// the TAR end-of-archive marker (two 512-byte zero blocks).
pub struct OvaWriter<W: Write + Seek> {
    writer: W,
    entries: Vec<ManifestEntry>,
    current_position: u64,
}

impl<W: Write + Seek> OvaWriter<W> {
    /// Create a new OVA writer.
    ///
    /// # Arguments
    ///
    /// * `writer` - The underlying writer (typically a file)
    ///
    /// # Returns
    ///
    /// A new OvaWriter ready to accept files.
    pub fn new(writer: W) -> Result<Self> {
        Ok(Self {
            writer,
            entries: Vec::new(),
            current_position: 0,
        })
    }

    /// Add a file to the OVA archive.
    ///
    /// The file is immediately written to the archive and its hash
    /// is recorded for the manifest.
    ///
    /// # Arguments
    ///
    /// * `name` - The filename within the archive
    /// * `data` - The file contents
    pub fn add_file(&mut self, name: &str, data: &[u8]) -> Result<()> {
        let entry_start = self.current_position;

        // Compute hash
        let hash = compute_sha256(data);

        // Write TAR header
        let header = create_tar_header(name, data.len() as u64);
        self.writer
            .write_all(&header)
            .map_err(|e| Error::ova(format!("failed to write TAR header: {}", e)))?;
        self.current_position += 512;

        // Write file data
        self.writer
            .write_all(data)
            .map_err(|e| Error::ova(format!("failed to write file data: {}", e)))?;
        self.current_position += data.len() as u64;

        // Pad to 512-byte boundary
        let padding_needed = (512 - (data.len() % 512)) % 512;
        if padding_needed > 0 {
            let padding = vec![0u8; padding_needed];
            self.writer
                .write_all(&padding)
                .map_err(|e| Error::ova(format!("failed to write padding: {}", e)))?;
            self.current_position += padding_needed as u64;
        }

        // Record for manifest
        self.entries.push(ManifestEntry {
            filename: name.to_string(),
            hash,
            data_offset: entry_start + 512,
            len: data.len() as u64,
        });

        Ok(())
    }

    /// Begin adding a large file to the OVA archive using streaming.
    ///
    /// This is useful for large files that shouldn't be buffered entirely
    /// in memory. The caller writes data to the returned `StreamingFileWriter`,
    /// which computes the hash incrementally.
    ///
    /// # Arguments
    ///
    /// * `name` - The filename within the archive
    /// * `size` - The exact size of the file in bytes (must be known in advance)
    ///
    /// # Returns
    ///
    /// A `StreamingFileWriter` that the caller writes to.
    pub fn add_file_streaming(
        &mut self,
        name: &str,
        size: u64,
    ) -> Result<StreamingFileWriter<'_, W>> {
        let header_start = self.current_position;

        // Write TAR header
        let header = create_tar_header(name, size);
        self.writer
            .write_all(&header)
            .map_err(|e| Error::ova(format!("failed to write TAR header: {}", e)))?;
        self.current_position += 512;

        Ok(StreamingFileWriter {
            ova_writer: self,
            filename: name.to_string(),
            header_start,
            header,
            expected_size: Some(size),
            hasher: Sha256::new(),
            bytes_written: 0,
        })
    }

    /// Begin adding a large file to the OVA archive without knowing its size.
    ///
    /// A placeholder TAR header with size 0 is written; `StreamingFileWriter::finish`
    /// seeks back and patches the real size. Use for content generated while
    /// streaming (e.g. a compressed VMDK) that must not be buffered in memory.
    ///
    /// # Arguments
    ///
    /// * `name` - The filename within the archive
    ///
    /// # Returns
    ///
    /// A `StreamingFileWriter` that the caller writes to.
    pub fn add_file_streaming_unsized(&mut self, name: &str) -> Result<StreamingFileWriter<'_, W>> {
        let header_start = self.current_position;

        // Write TAR header with a placeholder size
        let header = create_tar_header(name, 0);
        self.writer
            .write_all(&header)
            .map_err(|e| Error::ova(format!("failed to write TAR header: {}", e)))?;
        self.current_position += 512;

        Ok(StreamingFileWriter {
            ova_writer: self,
            filename: name.to_string(),
            header_start,
            header,
            expected_size: None,
            hasher: Sha256::new(),
            bytes_written: 0,
        })
    }

    /// Rewrite an already-added file's content in place.
    ///
    /// The new content must not be longer than the reserved length: the
    /// declared size, header, and checksum stay untouched and the reserved
    /// remainder is filled with spaces (trailing whitespace is valid XML),
    /// keeping the archive layout unchanged. The manifest hash is updated
    /// to cover the rewritten content. Used for OVF descriptors written
    /// before streaming whose disk sizes are only known afterwards.
    pub fn rewrite_file(&mut self, name: &str, content: &[u8]) -> Result<()> {
        let (data_offset, len) = {
            let entry = self
                .entries
                .iter()
                .find(|e| e.filename == name)
                .ok_or_else(|| Error::ova(format!("file '{}' not found in OVA", name)))?;
            (entry.data_offset, entry.len)
        };
        if content.len() as u64 > len {
            return Err(Error::ova(format!(
                "new content of {} bytes exceeds reserved size {} for '{}'",
                content.len(),
                len,
                name
            )));
        }

        self.writer
            .seek(SeekFrom::Start(data_offset))
            .map_err(|e| Error::ova(format!("failed to seek for rewrite: {}", e)))?;
        self.writer
            .write_all(content)
            .map_err(|e| Error::ova(format!("failed to rewrite file content: {}", e)))?;
        let filler = vec![b' '; (len as usize) - content.len()];
        self.writer
            .write_all(&filler)
            .map_err(|e| Error::ova(format!("failed to write rewrite filler: {}", e)))?;
        self.writer
            .seek(SeekFrom::Start(self.current_position))
            .map_err(|e| Error::ova(format!("failed to restore writer position: {}", e)))?;

        let mut full = content.to_vec();
        full.resize(len as usize, b' ');
        let hash = compute_sha256(&full);
        let entry = self
            .entries
            .iter_mut()
            .find(|e| e.filename == name)
            .expect("entry looked up above");
        entry.hash = hash;
        Ok(())
    }

    /// Finish writing the OVA archive.
    ///
    /// This writes the manifest file (if any files were added) and the
    /// TAR end-of-archive marker (two 512-byte zero blocks).
    ///
    /// # Returns
    ///
    /// The underlying writer.
    pub fn finish(mut self) -> Result<W> {
        // Generate and write manifest if we have entries
        if !self.entries.is_empty() {
            let manifest = self.generate_manifest();
            let manifest_bytes = manifest.as_bytes();

            // Write manifest file
            let header = create_tar_header("manifest.mf", manifest_bytes.len() as u64);
            self.writer
                .write_all(&header)
                .map_err(|e| Error::ova(format!("failed to write manifest header: {}", e)))?;

            self.writer
                .write_all(manifest_bytes)
                .map_err(|e| Error::ova(format!("failed to write manifest: {}", e)))?;

            // Pad manifest to 512-byte boundary
            let padding_needed = (512 - (manifest_bytes.len() % 512)) % 512;
            if padding_needed > 0 {
                let padding = vec![0u8; padding_needed];
                self.writer
                    .write_all(&padding)
                    .map_err(|e| Error::ova(format!("failed to write manifest padding: {}", e)))?;
            }
        }

        // Write TAR end-of-archive marker (two 512-byte zero blocks)
        let end_marker = [0u8; 1024];
        self.writer
            .write_all(&end_marker)
            .map_err(|e| Error::ova(format!("failed to write TAR end marker: {}", e)))?;

        Ok(self.writer)
    }

    /// Generate manifest content.
    fn generate_manifest(&self) -> String {
        self.entries
            .iter()
            .map(|entry| format!("SHA256({})= {}\n", entry.filename, entry.hash))
            .collect()
    }
}

/// A writer for streaming large files into an OVA archive.
///
/// This struct wraps the OVA writer and computes the SHA256 hash
/// incrementally as data is written. When finished, it pads the
/// file to a 512-byte boundary and records the hash for the manifest.
pub struct StreamingFileWriter<'a, W: Write + Seek> {
    ova_writer: &'a mut OvaWriter<W>,
    filename: String,
    /// Offset of this entry's TAR header (for unsized size patching).
    header_start: u64,
    /// Retained copy of the entry's header; the unsized path patches it
    /// and rewrites it whole with a fresh checksum.
    header: [u8; 512],
    /// Expected byte count when known in advance; `None` patches on finish.
    expected_size: Option<u64>,
    hasher: Sha256,
    bytes_written: u64,
}

impl<'a, W: Write + Seek> StreamingFileWriter<'a, W> {
    /// Finish writing the file.
    ///
    /// This pads the file to a 512-byte boundary and records
    /// the hash for the manifest. For unsized files it also seeks
    /// back and patches the size field in the TAR header, recomputing its
    /// checksum.
    ///
    /// # Returns
    ///
    /// The number of bytes written.
    ///
    /// # Errors
    ///
    /// Error if the wrong number of bytes were written.
    pub fn finish(mut self) -> Result<u64> {
        if let Some(expected) = self.expected_size {
            if self.bytes_written != expected {
                return Err(Error::ova(format!(
                    "expected {} bytes but wrote {} bytes for file '{}'",
                    expected, self.bytes_written, self.filename
                )));
            }
        } else {
            // Patch the retained header (sizes above 8 GiB need GNU
            // base-256) and rewrite it whole with a fresh checksum; a
            // stale checksum makes TAR readers reject the entry.
            patch_header_size(&mut self.header, self.bytes_written);
            self.ova_writer
                .writer
                .seek(SeekFrom::Start(self.header_start))
                .map_err(|e| {
                    Error::ova(format!("failed to seek TAR header for patching: {}", e))
                })?;
            self.ova_writer
                .writer
                .write_all(&self.header)
                .map_err(|e| Error::ova(format!("failed to patch TAR header size: {}", e)))?;
        }

        // Compute final hash
        let hash = hex_encode(&self.hasher.finalize());

        // Restore position to the end of the file data
        let end_pos = self.header_start + 512 + self.bytes_written;
        self.ova_writer
            .writer
            .seek(SeekFrom::Start(end_pos))
            .map_err(|e| Error::ova(format!("failed to seek after streaming file: {}", e)))?;
        self.ova_writer.current_position = end_pos;

        // Pad to 512-byte boundary
        let padding_needed = (512 - (self.bytes_written as usize % 512)) % 512;
        if padding_needed > 0 {
            let padding = vec![0u8; padding_needed];
            self.ova_writer
                .writer
                .write_all(&padding)
                .map_err(|e| Error::ova(format!("failed to write padding: {}", e)))?;
            self.ova_writer.current_position += padding_needed as u64;
        }

        // Record for manifest
        self.ova_writer.entries.push(ManifestEntry {
            filename: self.filename,
            hash,
            data_offset: self.header_start + 512,
            len: self.bytes_written,
        });

        Ok(self.bytes_written)
    }
}

impl<'a, W: Write + Seek> Write for StreamingFileWriter<'a, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // Check if this would exceed expected size
        if let Some(expected) = self.expected_size {
            if self.bytes_written + buf.len() as u64 > expected {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("write would exceed expected size of {} bytes", expected),
                ));
            }
        }

        let n = self.ova_writer.writer.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.bytes_written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.ova_writer.writer.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn test_sha256_computation() {
        let data = b"hello world";
        let hash = compute_sha256(data);
        assert_eq!(
            hash,
            "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9"
        );
    }

    #[test]
    fn test_sha256_empty() {
        let data = b"";
        let hash = compute_sha256(data);
        assert_eq!(
            hash,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn test_sha256_writer() {
        let buffer = Vec::new();
        let mut writer = Sha256Writer::new(buffer);
        writer.write_all(b"hello ").unwrap();
        writer.write_all(b"world").unwrap();
        let (_, hash, bytes) = writer.finish();
        assert_eq!(
            hash,
            "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9"
        );
        assert_eq!(bytes, 11);
    }

    #[test]
    fn test_tar_header_name() {
        let header = create_tar_header("test.ovf", 100);
        // Name starts at offset 0
        assert_eq!(&header[0..8], b"test.ovf");
        assert_eq!(header[8], 0); // null terminated
    }

    #[test]
    fn test_tar_header_mode() {
        let header = create_tar_header("test.ovf", 100);
        // Mode at offset 100
        assert_eq!(&header[100..107], b"0000644");
    }

    #[test]
    fn test_tar_header_size() {
        let header = create_tar_header("test.ovf", 1234);
        // Size at offset 124 (12 bytes octal)
        assert_eq!(&header[124..135], b"00000002322"); // 1234 in octal
    }

    #[test]
    fn test_tar_header_type_flag() {
        let header = create_tar_header("test.ovf", 100);
        // Type flag at offset 156
        assert_eq!(header[156], b'0');
    }

    #[test]
    fn test_tar_header_ustar() {
        let header = create_tar_header("test.ovf", 100);
        // USTAR indicator at offset 257
        assert_eq!(&header[257..263], b"ustar\0");
        assert_eq!(&header[263..265], b"00");
    }

    #[test]
    fn test_ova_tar_structure() {
        let buffer = Cursor::new(Vec::new());
        let mut writer = OvaWriter::new(buffer).unwrap();
        writer.add_file("test.txt", b"hello").unwrap();
        let result = writer.finish().unwrap();

        let data = result.into_inner();

        // First 512 bytes are the header for test.txt
        // Check filename in first 100 bytes
        assert_eq!(&data[0..8], b"test.txt");

        // Check that TAR structure is valid - file content follows header
        assert_eq!(&data[512..517], b"hello");
    }

    #[test]
    fn test_ova_manifest_generation() {
        let buffer = Cursor::new(Vec::new());
        let mut writer = OvaWriter::new(buffer).unwrap();
        writer.add_file("file1.ovf", b"content1").unwrap();
        writer.add_file("file2.vmdk", b"content2").unwrap();
        let result = writer.finish().unwrap();

        let data = result.into_inner();

        // Find manifest.mf in the archive
        let manifest_header_pos = find_file_in_tar(&data, "manifest.mf");
        assert!(manifest_header_pos.is_some());

        let manifest_pos = manifest_header_pos.unwrap() + 512;
        let manifest_content =
            String::from_utf8_lossy(&data[manifest_pos..manifest_pos + 200]).to_string();

        // Check manifest format
        assert!(manifest_content.contains("SHA256(file1.ovf)= "));
        assert!(manifest_content.contains("SHA256(file2.vmdk)= "));
    }

    #[test]
    fn test_ova_streaming_write() {
        let buffer = Cursor::new(Vec::new());
        let mut ova_writer = OvaWriter::new(buffer).unwrap();

        let data = b"streaming content";
        {
            let mut stream_writer = ova_writer
                .add_file_streaming("stream.txt", data.len() as u64)
                .unwrap();
            stream_writer.write_all(data).unwrap();
            stream_writer.finish().unwrap();
        }

        let result = ova_writer.finish().unwrap();
        let archive_data = result.into_inner();

        // Check filename
        assert_eq!(&archive_data[0..10], b"stream.txt");

        // Check content
        assert_eq!(&archive_data[512..512 + data.len()], data);
    }

    #[test]
    fn test_ova_streaming_size_mismatch() {
        let buffer = Cursor::new(Vec::new());
        let mut ova_writer = OvaWriter::new(buffer).unwrap();

        {
            let mut stream_writer = ova_writer.add_file_streaming("test.txt", 100).unwrap();
            stream_writer.write_all(b"short").unwrap();
            let result = stream_writer.finish();
            assert!(result.is_err());
        }
    }

    #[test]
    fn test_ova_streaming_unsized() {
        let buffer = Cursor::new(Vec::new());
        let mut ova_writer = OvaWriter::new(buffer).unwrap();

        // Content whose length is not known up front and is not 512-aligned
        let content = vec![0xABu8; 1000];
        let written;
        {
            let mut stream_writer = ova_writer.add_file_streaming_unsized("blob.bin").unwrap();
            stream_writer.write_all(&content).unwrap();
            written = stream_writer.finish().unwrap();
        }
        assert_eq!(written, content.len() as u64);

        let data = ova_writer.finish().unwrap().into_inner();

        // Header size field patched to the real length (octal at offset 124)
        let size_str = std::str::from_utf8(&data[124..135]).unwrap();
        let size = u64::from_str_radix(size_str.trim_matches('\0').trim(), 8).unwrap();
        assert_eq!(size, 1000);

        // Content follows the header
        assert_eq!(&data[512..1512], &content[..]);

        // Manifest records the streamed hash; archive stays 512-aligned
        let manifest_pos = find_file_in_tar(&data, "manifest.mf").unwrap();
        let manifest = String::from_utf8_lossy(&data[manifest_pos + 512..]).to_string();
        assert!(manifest.contains("SHA256(blob.bin)= "));
        assert!(manifest.contains(&compute_sha256(&content)));
        assert_eq!(data.len() % 512, 0);
    }

    #[test]
    fn test_tar_size_encoding_boundaries() {
        // Largest USTAR-octal size: 11 digits max = 8 GiB - 1
        assert_eq!(&encode_tar_size(8_589_934_591), b"77777777777\0");
        assert_eq!(&encode_tar_size(0), b"00000000000\0");
        // One byte above the octal range switches to GNU base-256
        let field = encode_tar_size(8_589_934_592);
        assert_eq!(field[0], 0x80);
        assert_eq!(&field[1..4], &[0, 0, 0]);
        assert_eq!(&field[4..12], &8_589_934_592u64.to_be_bytes());
    }

    #[test]
    fn test_patch_header_size_large_keeps_mtime_and_checksum() {
        // Regression: sizes needing 12 octal digits used to overflow the
        // 12-byte field, clobbering the mtime and leaving a stale checksum.
        let size = 15_587_763_200u64;
        let mut header = create_tar_header_with_mtime("RockyDev.vmdk", 0, 1_798_028_957);
        patch_header_size(&mut header, size);
        assert_eq!(header[124], 0x80);
        assert_eq!(&header[128..136], &size.to_be_bytes());
        assert_eq!(&header[136..147], b"15312737235");
        assert_eq!(header[147], 0);
        let mut work = header;
        work[148..156].copy_from_slice(b"        ");
        let sum: u32 = work.iter().map(|&b| b as u32).sum();
        let stored =
            u32::from_str_radix(std::str::from_utf8(&header[148..154]).unwrap(), 8).unwrap();
        assert_eq!(stored, sum);
    }

    #[test]
    fn test_ova_streaming_unsized_checksum_valid() {
        let buffer = Cursor::new(Vec::new());
        let mut ova_writer = OvaWriter::new(buffer).unwrap();
        {
            let mut stream_writer = ova_writer.add_file_streaming_unsized("blob.bin").unwrap();
            stream_writer.write_all(&[0xABu8; 1000]).unwrap();
            stream_writer.finish().unwrap();
        }
        let data = ova_writer.finish().unwrap().into_inner();
        // Stored checksum matches the standard recomputation (this was
        // stale before the fix, which made TAR readers reject the entry)
        let mut work = data[..512].to_vec();
        work[148..156].copy_from_slice(b"        ");
        let sum: u32 = work.iter().map(|&b| b as u32).sum();
        let stored = u32::from_str_radix(std::str::from_utf8(&data[148..154]).unwrap(), 8).unwrap();
        assert_eq!(stored, sum);
    }

    #[test]
    fn test_rewrite_file_updates_content_and_hash() {
        let buffer = Cursor::new(Vec::new());
        let mut ova_writer = OvaWriter::new(buffer).unwrap();
        let placeholder = b"<ovf>size=00000000000000000000</ovf>";
        ova_writer.add_file("disk.ovf", placeholder).unwrap();
        {
            let mut stream = ova_writer.add_file_streaming_unsized("disk.vmdk").unwrap();
            stream.write_all(b"streamdata").unwrap();
            stream.finish().unwrap();
        }

        let final_content = b"<ovf>size=16540948992</ovf>";
        ova_writer
            .rewrite_file("disk.ovf", &final_content[..])
            .unwrap();

        let data = ova_writer.finish().unwrap().into_inner();

        // Final content is in the archive at the original position
        assert!(std::str::from_utf8(&data)
            .unwrap()
            .contains(std::str::from_utf8(&final_content[..]).unwrap()));

        // Declared size and header checksum are unchanged (layout intact)
        let size = u64::from_str_radix(std::str::from_utf8(&data[124..135]).unwrap(), 8).unwrap();
        assert_eq!(size, placeholder.len() as u64);
        let mut work = data[..512].to_vec();
        work[148..156].copy_from_slice(b"        ");
        let sum: u32 = work.iter().map(|&b| b as u32).sum();
        let stored = u32::from_str_radix(std::str::from_utf8(&data[148..154]).unwrap(), 8).unwrap();
        assert_eq!(stored, sum);

        // Manifest hash covers the rewritten content including filler
        let manifest_pos = find_file_in_tar(&data, "manifest.mf").unwrap();
        let manifest = String::from_utf8_lossy(&data[manifest_pos + 512..]).to_string();
        let mut full = final_content.to_vec();
        full.resize(placeholder.len(), b' ');
        assert!(manifest.contains(&compute_sha256(&full)));
    }

    #[test]
    fn test_ova_padding() {
        let buffer = Cursor::new(Vec::new());
        let mut writer = OvaWriter::new(buffer).unwrap();

        // Add a file with non-512-aligned size
        writer.add_file("test.txt", b"hello").unwrap(); // 5 bytes

        let result = writer.finish().unwrap();
        let data = result.into_inner();

        // Total size should be:
        // - 512 bytes header for test.txt
        // - 512 bytes for content (5 bytes + 507 padding)
        // - 512 bytes header for manifest.mf
        // - 512 bytes for manifest content (padded)
        // - 1024 bytes for TAR end marker
        // All sizes should be 512-aligned
        assert_eq!(data.len() % 512, 0);
    }

    /// Helper function to find a file in a TAR archive.
    fn find_file_in_tar(data: &[u8], filename: &str) -> Option<usize> {
        let mut pos = 0;
        while pos + 512 <= data.len() {
            // Check if this is an empty block (end of archive)
            if data[pos..pos + 512].iter().all(|&b| b == 0) {
                break;
            }

            // Extract filename from header
            let name_end = data[pos..pos + 100]
                .iter()
                .position(|&b| b == 0)
                .unwrap_or(100);
            let name = std::str::from_utf8(&data[pos..pos + name_end]).ok()?;

            if name == filename {
                return Some(pos);
            }

            // Parse size to skip to next header
            let size_str = std::str::from_utf8(&data[pos + 124..pos + 135]).ok()?;
            let size = u64::from_str_radix(size_str.trim_matches('\0').trim(), 8).ok()?;

            // Move to next header (header + content + padding)
            let content_blocks = size.div_ceil(512);
            pos += 512 + (content_blocks * 512) as usize;
        }
        None
    }
}
