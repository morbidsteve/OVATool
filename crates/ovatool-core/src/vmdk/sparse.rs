//! Sparse VMDK reader.
//!
//! This module provides functionality for reading hosted sparse VMDK files
//! (monolithicSparse, twoGbMaxExtentSparse) and extracting the virtual disk data.

use crate::error::{Error, Result};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Mutex;

use super::stream::{SECTOR_SIZE, VMDK_MAGIC};
use super::READ_BUFFER_SIZE;

/// Flags in sparse VMDK header.
const FLAG_VALID_NEWLINE: u32 = 1 << 0;
const FLAG_REDUNDANT_GRAIN_TABLE: u32 = 1 << 1;
const FLAG_COMPRESSED: u32 = 1 << 16;
const FLAG_MARKERS: u32 = 1 << 17;

/// A reader for sparse VMDK files.
///
/// This reader handles hosted sparse VMDKs (monolithicSparse, twoGbMaxExtentSparse)
/// which store data in grain tables with optional compression.
pub struct SparseVmdkReader {
    /// Buffered file handle, seeked per grain table entry and grain read.
    file: Mutex<BufReader<File>>,
    /// Total file length in bytes (bounds for table and grain reads).
    length: u64,
    /// Parsed header.
    header: SparseHeader,
    /// Grain directory entries (offsets to grain tables in sectors).
    grain_directory: Vec<u32>,
    /// Total virtual disk size in bytes.
    capacity_bytes: u64,
}

/// Parsed sparse VMDK header.
#[derive(Debug, Clone)]
struct SparseHeader {
    version: u32,
    flags: u32,
    capacity: u64,
    grain_size: u64,
    descriptor_offset: u64,
    descriptor_size: u64,
    num_gtes_per_gt: u32,
    gd_offset: u64,
}

impl SparseHeader {
    /// Parse header from bytes.
    fn from_bytes(data: &[u8]) -> Result<Self> {
        if data.len() < 512 {
            return Err(Error::vmdk("Sparse header too short"));
        }

        let magic = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
        if magic != VMDK_MAGIC {
            return Err(Error::vmdk(format!(
                "Invalid VMDK magic: expected 0x{:X}, got 0x{:X}",
                VMDK_MAGIC, magic
            )));
        }

        let version = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
        let flags = u32::from_le_bytes([data[8], data[9], data[10], data[11]]);
        let capacity = u64::from_le_bytes([
            data[12], data[13], data[14], data[15], data[16], data[17], data[18], data[19],
        ]);
        let grain_size = u64::from_le_bytes([
            data[20], data[21], data[22], data[23], data[24], data[25], data[26], data[27],
        ]);
        let descriptor_offset = u64::from_le_bytes([
            data[28], data[29], data[30], data[31], data[32], data[33], data[34], data[35],
        ]);
        let descriptor_size = u64::from_le_bytes([
            data[36], data[37], data[38], data[39], data[40], data[41], data[42], data[43],
        ]);
        let num_gtes_per_gt = u32::from_le_bytes([data[44], data[45], data[46], data[47]]);
        // Skip rgdOffset at 48-55
        let gd_offset = u64::from_le_bytes([
            data[56], data[57], data[58], data[59], data[60], data[61], data[62], data[63],
        ]);

        Ok(Self {
            version,
            flags,
            capacity,
            grain_size,
            descriptor_offset,
            descriptor_size,
            num_gtes_per_gt,
            gd_offset,
        })
    }

    /// Check if grains are compressed.
    fn is_compressed(&self) -> bool {
        (self.flags & FLAG_COMPRESSED) != 0
    }

    /// Check if this is a streamOptimized VMDK with markers.
    fn has_markers(&self) -> bool {
        (self.flags & FLAG_MARKERS) != 0
    }

    /// Calculate the number of grain directory entries.
    fn num_gd_entries(&self) -> u64 {
        let grains_total = (self.capacity + self.grain_size - 1) / self.grain_size;
        (grains_total + self.num_gtes_per_gt as u64 - 1) / self.num_gtes_per_gt as u64
    }
}

impl SparseVmdkReader {
    /// Opens a sparse VMDK file and creates a reader.
    ///
    /// # Arguments
    ///
    /// * `path` - Path to the sparse VMDK file.
    ///
    /// # Returns
    ///
    /// A `Result` containing the `SparseVmdkReader` on success.
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path).map_err(|e| Error::io(e, path))?;
        let length = file.metadata().map_err(|e| Error::io(e, path))?.len();
        let mut file = BufReader::with_capacity(READ_BUFFER_SIZE, file);

        // Parse header
        let mut header_bytes = vec![0u8; SECTOR_SIZE as usize];
        file.read_exact(&mut header_bytes)
            .map_err(|e| Error::io(e, path))?;
        let header = SparseHeader::from_bytes(&header_bytes)?;

        // Validate version
        if header.version > 3 {
            return Err(Error::vmdk(format!(
                "Unsupported sparse VMDK version: {}",
                header.version
            )));
        }

        // StreamOptimized VMDKs with markers need special handling
        if header.has_markers() {
            return Err(Error::vmdk(
                "StreamOptimized VMDKs with markers are not supported for reading. \
                 Please use a flat or hosted sparse VMDK.",
            ));
        }

        // Read grain directory
        let gd_offset_bytes = header.gd_offset * SECTOR_SIZE;
        let num_gd_entries = header.num_gd_entries() as usize;

        if gd_offset_bytes + num_gd_entries as u64 * 4 > length {
            return Err(Error::vmdk("Grain directory extends beyond file"));
        }

        file.seek(SeekFrom::Start(gd_offset_bytes))
            .map_err(|e| Error::io(e, path))?;
        let mut gd_bytes = vec![0u8; num_gd_entries * 4];
        file.read_exact(&mut gd_bytes)
            .map_err(|e| Error::io(e, path))?;
        let mut grain_directory = Vec::with_capacity(num_gd_entries);
        for i in 0..num_gd_entries {
            let b = &gd_bytes[i * 4..i * 4 + 4];
            grain_directory.push(u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
        }

        let capacity_bytes = header.capacity * SECTOR_SIZE;

        Ok(Self {
            file: Mutex::new(file),
            length,
            header,
            grain_directory,
            capacity_bytes,
        })
    }

    /// Returns the virtual disk capacity in bytes.
    pub fn capacity(&self) -> u64 {
        self.capacity_bytes
    }

    /// Returns the grain size in bytes.
    pub fn grain_size_bytes(&self) -> u64 {
        self.header.grain_size * SECTOR_SIZE
    }

    /// Reads a grain at the given grain index.
    ///
    /// Returns the grain data, or a zero-filled buffer if the grain is not allocated.
    fn read_grain(&self, grain_index: u64) -> Result<Vec<u8>> {
        let grain_size_bytes = self.grain_size_bytes() as usize;
        let gtes_per_gt = self.header.num_gtes_per_gt as u64;

        // Find which grain table this grain belongs to
        let gt_index = grain_index / gtes_per_gt;
        let gte_index = grain_index % gtes_per_gt;

        // Get grain table offset from grain directory
        if gt_index >= self.grain_directory.len() as u64 {
            // Beyond grain directory - return zeros
            return Ok(vec![0u8; grain_size_bytes]);
        }

        let gt_offset_sectors = self.grain_directory[gt_index as usize];
        if gt_offset_sectors == 0 {
            // Grain table not allocated - return zeros
            return Ok(vec![0u8; grain_size_bytes]);
        }

        // Read grain table entry
        let gt_offset_bytes = gt_offset_sectors as u64 * SECTOR_SIZE;
        let gte_offset = gt_offset_bytes + gte_index * 4;

        if gte_offset + 4 > self.length {
            return Err(Error::vmdk("Grain table entry extends beyond file"));
        }

        let mut file = self
            .file
            .lock()
            .map_err(|_| Error::vmdk("grain reader lock poisoned"))?;

        file.seek(SeekFrom::Start(gte_offset))
            .map_err(|e| Error::vmdk(format!("Failed to seek grain table entry: {}", e)))?;
        let mut gte_bytes = [0u8; 4];
        file.read_exact(&mut gte_bytes)
            .map_err(|e| Error::vmdk(format!("Failed to read grain table entry: {}", e)))?;
        let grain_offset_sectors = u32::from_le_bytes(gte_bytes);

        if grain_offset_sectors == 0 {
            // Grain not allocated - return zeros
            return Ok(vec![0u8; grain_size_bytes]);
        }

        // Read grain data
        let grain_offset_bytes = grain_offset_sectors as u64 * SECTOR_SIZE;

        if self.header.is_compressed() {
            // Compressed grain - need to decompress
            self.read_compressed_grain(&mut file, grain_offset_bytes, grain_size_bytes)
        } else {
            // Uncompressed grain - direct read
            let end = grain_offset_bytes + grain_size_bytes as u64;
            if end > self.length {
                return Err(Error::vmdk("Grain extends beyond file"));
            }
            file.seek(SeekFrom::Start(grain_offset_bytes))
                .map_err(|e| Error::vmdk(format!("Failed to seek grain: {}", e)))?;
            let mut grain = vec![0u8; grain_size_bytes];
            file.read_exact(&mut grain)
                .map_err(|e| Error::vmdk(format!("Failed to read grain: {}", e)))?;
            Ok(grain)
        }
    }

    /// Reads and decompresses a compressed grain.
    fn read_compressed_grain(
        &self,
        file: &mut BufReader<File>,
        offset: u64,
        uncompressed_size: usize,
    ) -> Result<Vec<u8>> {
        // Compressed grains have a 12-byte header: LBA (8 bytes) + size (4 bytes)
        if offset + 12 > self.length {
            return Err(Error::vmdk("Compressed grain header extends beyond file"));
        }

        file.seek(SeekFrom::Start(offset))
            .map_err(|e| Error::vmdk(format!("Failed to seek grain marker: {}", e)))?;
        let mut marker = [0u8; 12];
        file.read_exact(&mut marker)
            .map_err(|e| Error::vmdk(format!("Failed to read grain marker: {}", e)))?;
        let compressed_size =
            u32::from_le_bytes([marker[8], marker[9], marker[10], marker[11]]) as usize;

        let data_offset = offset + 12;
        if data_offset + compressed_size as u64 > self.length {
            return Err(Error::vmdk("Compressed grain data extends beyond file"));
        }

        let mut compressed_data = vec![0u8; compressed_size];
        file.read_exact(&mut compressed_data)
            .map_err(|e| Error::vmdk(format!("Failed to read grain data: {}", e)))?;

        // Decompress using DEFLATE
        use flate2::read::DeflateDecoder;

        let mut decoder = DeflateDecoder::new(&compressed_data[..]);
        let mut decompressed = vec![0u8; uncompressed_size];
        decoder
            .read_exact(&mut decompressed)
            .map_err(|e| Error::vmdk(format!("Failed to decompress grain: {}", e)))?;

        Ok(decompressed)
    }

    /// Returns an iterator over the grains of the virtual disk.
    ///
    /// Yields one full grain per iteration, in order. Unallocated grains
    /// yield zero-filled buffers; a capacity that is not grain-aligned
    /// yields a final zero-padded grain.
    pub fn grains(&self) -> SparseGrainIterator<'_> {
        let grain_size = self.grain_size_bytes();
        let total_grains = self.capacity_bytes.div_ceil(grain_size);
        SparseGrainIterator {
            reader: self,
            next_grain: 0,
            total_grains,
        }
    }
}

/// Iterator over grains of a sparse VMDK.
///
/// Yields one full grain per iteration, in order. Unallocated grains yield
/// zero-filled buffers.
pub struct SparseGrainIterator<'a> {
    reader: &'a SparseVmdkReader,
    next_grain: u64,
    total_grains: u64,
}

impl Iterator for SparseGrainIterator<'_> {
    type Item = Result<Vec<u8>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.next_grain >= self.total_grains {
            return None;
        }
        let grain_index = self.next_grain;
        self.next_grain += 1;
        Some(self.reader.read_grain(grain_index))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = (self.total_grains - self.next_grain) as usize;
        (remaining, Some(remaining))
    }
}

impl ExactSizeIterator for SparseGrainIterator<'_> {}

/// Check if a file is a sparse VMDK by reading its magic number.
pub fn is_sparse_vmdk(path: &Path) -> Result<bool> {
    use std::io::Read;

    let mut file = File::open(path).map_err(|e| Error::io(e, path))?;
    let mut magic_bytes = [0u8; 4];

    match file.read_exact(&mut magic_bytes) {
        Ok(_) => {
            let magic = u32::from_le_bytes(magic_bytes);
            Ok(magic == VMDK_MAGIC)
        }
        Err(_) => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sparse_header_from_bytes() {
        let mut header_bytes = vec![0u8; 512];
        // Magic
        header_bytes[0..4].copy_from_slice(&VMDK_MAGIC.to_le_bytes());
        // Version
        header_bytes[4..8].copy_from_slice(&1u32.to_le_bytes());
        // Flags
        header_bytes[8..12].copy_from_slice(&1u32.to_le_bytes());
        // Capacity (1000 sectors)
        header_bytes[12..20].copy_from_slice(&1000u64.to_le_bytes());
        // Grain size (128 sectors)
        header_bytes[20..28].copy_from_slice(&128u64.to_le_bytes());
        // Descriptor offset (1 sector)
        header_bytes[28..36].copy_from_slice(&1u64.to_le_bytes());
        // Descriptor size (20 sectors)
        header_bytes[36..44].copy_from_slice(&20u64.to_le_bytes());
        // numGTEsPerGT (512)
        header_bytes[44..48].copy_from_slice(&512u32.to_le_bytes());
        // rgdOffset (0)
        header_bytes[48..56].copy_from_slice(&0u64.to_le_bytes());
        // gdOffset (100)
        header_bytes[56..64].copy_from_slice(&100u64.to_le_bytes());

        let header = SparseHeader::from_bytes(&header_bytes).unwrap();
        assert_eq!(header.version, 1);
        assert_eq!(header.capacity, 1000);
        assert_eq!(header.grain_size, 128);
        assert_eq!(header.gd_offset, 100);
    }

    #[test]
    fn test_invalid_magic() {
        let header_bytes = vec![0u8; 512];
        let result = SparseHeader::from_bytes(&header_bytes);
        assert!(result.is_err());
    }

    /// Build a minimal uncompressed hosted-sparse VMDK image.
    ///
    /// Layout: header (sector 0), grain directory (sector 1), grain table
    /// (sector 2), then grain data. Grains beyond `allocated_grains` have a
    /// zero grain-table entry (unallocated).
    fn build_sparse_vmdk(capacity_sectors: u64, allocated_grains: u64, fill: u8) -> Vec<u8> {
        let grain_size_sectors = 128u64;
        let grain_size_bytes = (grain_size_sectors * SECTOR_SIZE) as usize;
        let data_start = 6u64;
        let mut buf = vec![
            0u8;
            ((data_start + allocated_grains * grain_size_sectors) * SECTOR_SIZE)
                as usize
        ];

        // Header
        buf[0..4].copy_from_slice(&VMDK_MAGIC.to_le_bytes());
        buf[4..8].copy_from_slice(&1u32.to_le_bytes());
        buf[8..12].copy_from_slice(&0u32.to_le_bytes());
        buf[12..20].copy_from_slice(&capacity_sectors.to_le_bytes());
        buf[20..28].copy_from_slice(&grain_size_sectors.to_le_bytes());
        buf[44..48].copy_from_slice(&512u32.to_le_bytes());
        buf[56..64].copy_from_slice(&1u64.to_le_bytes());

        // Grain directory at sector 1 -> grain table at sector 2
        buf[512..516].copy_from_slice(&2u32.to_le_bytes());

        // Grain table: grain i lives at sector 6 + i * 128
        for i in 0..allocated_grains as usize {
            let off = 1024 + i * 4;
            let sector = data_start + i as u64 * grain_size_sectors;
            buf[off..off + 4].copy_from_slice(&(sector as u32).to_le_bytes());
        }

        // Grain data
        for i in 0..allocated_grains as usize {
            let start = (data_start + i as u64 * grain_size_sectors) as usize * 512;
            for b in &mut buf[start..start + grain_size_bytes] {
                *b = fill;
            }
        }
        buf
    }

    #[test]
    fn test_grains_iterator_yields_allocated_grains() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sparse.vmdk");
        std::fs::write(&path, build_sparse_vmdk(256, 2, 0xAA)).unwrap();

        let reader = SparseVmdkReader::open(&path).unwrap();
        let grains: Vec<Vec<u8>> = reader.grains().map(|g| g.unwrap()).collect();

        assert_eq!(grains.len(), 2);
        assert!(grains.iter().all(|g| g.len() == 64 * 1024));
        assert!(grains.iter().all(|g| g.iter().all(|&b| b == 0xAA)));
    }

    #[test]
    fn test_grains_iterator_pads_unaligned_capacity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sparse.vmdk");
        std::fs::write(&path, build_sparse_vmdk(300, 2, 0xAA)).unwrap();

        let reader = SparseVmdkReader::open(&path).unwrap();
        let grains: Vec<Vec<u8>> = reader.grains().map(|g| g.unwrap()).collect();

        // 300 sectors round up to 3 grains; the third is unallocated (zeros)
        assert_eq!(grains.len(), 3);
        assert!(grains[0].iter().all(|&b| b == 0xAA));
        assert!(grains[1].iter().all(|&b| b == 0xAA));
        assert!(grains[2].iter().all(|&b| b == 0));
    }

    #[test]
    fn test_grains_iterator_reads_compressed_grains() {
        use crate::vmdk::stream::compress_grain;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sparse.vmdk");
        let grain_size_bytes = 64 * 1024;
        let pattern = vec![0x5Au8; grain_size_bytes];
        let compressed = compress_grain(&pattern, 6).unwrap();

        // Compressed hosted-sparse VMDK: grain 0 stored as a 12-byte grain
        // marker followed by the deflate stream, grain 1 unallocated.
        let data_start = 6u64;
        let mut buf = vec![0u8; ((data_start + 128) * 512) as usize];
        buf[0..4].copy_from_slice(&VMDK_MAGIC.to_le_bytes());
        buf[4..8].copy_from_slice(&1u32.to_le_bytes());
        buf[8..12].copy_from_slice(&(1u32 << 16).to_le_bytes());
        buf[12..20].copy_from_slice(&256u64.to_le_bytes());
        buf[20..28].copy_from_slice(&128u64.to_le_bytes());
        buf[44..48].copy_from_slice(&512u32.to_le_bytes());
        buf[56..64].copy_from_slice(&1u64.to_le_bytes());
        buf[512..516].copy_from_slice(&2u32.to_le_bytes());
        buf[1024..1028].copy_from_slice(&6u32.to_le_bytes());

        let marker_off = (data_start * 512) as usize;
        buf[marker_off..marker_off + 8].copy_from_slice(&0u64.to_le_bytes());
        buf[marker_off + 8..marker_off + 12]
            .copy_from_slice(&(compressed.len() as u32).to_le_bytes());
        buf[marker_off + 12..marker_off + 12 + compressed.len()].copy_from_slice(&compressed);

        std::fs::write(&path, &buf).unwrap();

        let reader = SparseVmdkReader::open(&path).unwrap();
        let grains: Vec<Vec<u8>> = reader.grains().map(|g| g.unwrap()).collect();

        assert_eq!(grains.len(), 2);
        assert!(grains[0].iter().all(|&b| b == 0x5A));
        assert!(grains[1].iter().all(|&b| b == 0));
    }
}
