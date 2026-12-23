//! Export orchestrator for VM to OVA conversion.
//!
//! This module coordinates the full export pipeline:
//! 1. Parse VMX to get VM configuration and disk paths
//! 2. For each disk, read it in chunks, compress, and write streamOptimized VMDK
//! 3. Package everything into OVA with OVF descriptor and manifest
//!
//! # Example
//!
//! ```no_run
//! use ovatool_core::export::{export_vm, ExportOptions};
//! use std::path::Path;
//!
//! let vmx_path = Path::new("/path/to/vm.vmx");
//! let output_path = Path::new("/path/to/output.ova");
//! let options = ExportOptions::default();
//!
//! export_vm(vmx_path, output_path, options, None).unwrap();
//! ```

use std::fs::{self, File};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::ova::OvaWriter;
use crate::ovf::{DiskInfo, OvfBuilder};
use crate::pipeline::{CompressionLevel, Pipeline, PipelineConfig};
use crate::vmdk::{
    compress_grain, is_sparse_vmdk, parse_descriptor, Extent, ExtentType, SparseVmdkReader,
    StreamVmdkWriter, DEFAULT_GRAIN_SIZE, READ_BUFFER_SIZE, SECTOR_SIZE,
};
use crate::vmx::{parse_vmx, VmxConfig};

/// Default batch size for processing (16 MB).
pub const DEFAULT_CHUNK_SIZE: usize = 16 * 1024 * 1024;

/// Options for the export process.
#[derive(Debug, Clone)]
pub struct ExportOptions {
    /// Compression level for VMDK output.
    pub compression: CompressionLevel,
    /// Size of chunks to process (default 16 MB).
    pub chunk_size: usize,
    /// Number of threads to use (0 = auto).
    pub num_threads: usize,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            compression: CompressionLevel::Balanced,
            chunk_size: DEFAULT_CHUNK_SIZE,
            num_threads: 0,
        }
    }
}

impl ExportOptions {
    /// Create new export options with specified settings.
    pub fn new(compression: CompressionLevel, chunk_size: usize, num_threads: usize) -> Self {
        Self {
            compression,
            chunk_size,
            num_threads,
        }
    }

    /// Create options optimized for speed.
    pub fn fast() -> Self {
        Self {
            compression: CompressionLevel::Fast,
            chunk_size: DEFAULT_CHUNK_SIZE,
            num_threads: 0,
        }
    }

    /// Create options optimized for compression ratio.
    pub fn max_compression() -> Self {
        Self {
            compression: CompressionLevel::Max,
            chunk_size: DEFAULT_CHUNK_SIZE,
            num_threads: 0,
        }
    }
}

/// Phase of the export process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportPhase {
    /// Parsing VMX and VMDK descriptors.
    Parsing,
    /// Compressing disk data.
    Compressing,
    /// Writing to output file.
    Writing,
    /// Finalizing OVA (adding manifest, etc).
    Finalizing,
    /// Export complete.
    Complete,
}

impl std::fmt::Display for ExportPhase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExportPhase::Parsing => write!(f, "Parsing"),
            ExportPhase::Compressing => write!(f, "Compressing"),
            ExportPhase::Writing => write!(f, "Writing"),
            ExportPhase::Finalizing => write!(f, "Finalizing"),
            ExportPhase::Complete => write!(f, "Complete"),
        }
    }
}

/// Progress information for the export process.
#[derive(Debug, Clone)]
pub struct ExportProgress {
    /// Current phase of the export.
    pub phase: ExportPhase,
    /// Bytes processed so far.
    pub bytes_processed: u64,
    /// Total bytes to process.
    pub bytes_total: u64,
    /// Current disk being processed (1-indexed).
    pub current_disk: usize,
    /// Total number of disks.
    pub total_disks: usize,
}

impl ExportProgress {
    /// Create new progress information.
    pub fn new(phase: ExportPhase, total_bytes: u64, total_disks: usize) -> Self {
        Self {
            phase,
            bytes_processed: 0,
            bytes_total: total_bytes,
            current_disk: 0,
            total_disks,
        }
    }

    /// Calculate overall percentage complete.
    pub fn percent_complete(&self) -> f64 {
        if self.bytes_total == 0 {
            return match self.phase {
                ExportPhase::Complete => 100.0,
                _ => 0.0,
            };
        }
        (self.bytes_processed as f64 / self.bytes_total as f64) * 100.0
    }
}

/// Type alias for the progress callback function.
pub type ProgressCallback = Box<dyn Fn(ExportProgress) + Send>;

/// Detail information about a disk.
#[derive(Debug, Clone)]
pub struct DiskDetail {
    /// Filename of the VMDK descriptor file.
    pub filename: String,
    /// Size of the disk in bytes.
    pub size_bytes: u64,
    /// VMDK create type (e.g., "monolithicFlat", "twoGbMaxExtentSparse").
    pub create_type: String,
}

/// Summary information about a VM.
#[derive(Debug, Clone)]
pub struct VmInfo {
    /// Display name of the VM.
    pub name: String,
    /// Guest operating system type.
    pub guest_os: String,
    /// Memory size in megabytes.
    pub memory_mb: u32,
    /// Number of virtual CPUs.
    pub cpus: u32,
    /// Details about attached disks.
    pub disks: Vec<DiskDetail>,
    /// Total size of all disks in bytes.
    pub total_disk_size: u64,
}

/// Get information about a VM without exporting it.
///
/// # Arguments
///
/// * `vmx_path` - Path to the VMX file.
///
/// # Returns
///
/// Summary information about the VM.
pub fn get_vm_info(vmx_path: &Path) -> Result<VmInfo> {
    let config = parse_vmx(vmx_path)?;
    let vmx_dir = vmx_path
        .parent()
        .ok_or_else(|| Error::vmx_parse("VMX path has no parent directory"))?;

    let mut disks = Vec::new();
    let mut total_disk_size = 0u64;

    for disk_config in &config.disks {
        let vmdk_path = vmx_dir.join(&disk_config.file_name);

        // Try to read the VMDK descriptor or sparse header
        let (size_bytes, create_type) = if vmdk_path.exists() {
            // Check if this is a sparse VMDK (binary) or text descriptor
            if is_sparse_vmdk(&vmdk_path)? {
                // Sparse VMDK - read capacity from header
                let sparse_reader = SparseVmdkReader::open(&vmdk_path)?;
                (sparse_reader.capacity(), "monolithicSparse".to_string())
            } else {
                // Text descriptor
                let content =
                    fs::read_to_string(&vmdk_path).map_err(|e| Error::io(e, &vmdk_path))?;
                let descriptor = parse_descriptor(&content)?;
                (descriptor.disk_size_bytes(), descriptor.create_type.clone())
            }
        } else {
            // If descriptor doesn't exist, check for flat file
            let flat_name = disk_config.file_name.replace(".vmdk", "-flat.vmdk");
            let flat_path = vmx_dir.join(&flat_name);
            if flat_path.exists() {
                let metadata = fs::metadata(&flat_path).map_err(|e| Error::io(e, &flat_path))?;
                (metadata.len(), "monolithicFlat".to_string())
            } else {
                (0, "unknown".to_string())
            }
        };

        total_disk_size += size_bytes;
        disks.push(DiskDetail {
            filename: disk_config.file_name.clone(),
            size_bytes,
            create_type,
        });
    }

    Ok(VmInfo {
        name: config.display_name.clone(),
        guest_os: config.guest_os.clone(),
        memory_mb: config.memory_mb,
        cpus: config.num_cpus,
        disks,
        total_disk_size,
    })
}

/// Detected source disk layout and capacity.
enum DiskType {
    /// Single monolithic sparse VMDK file
    MonolithicSparse(std::path::PathBuf),
    /// Flat VMDK with separate data file
    Flat(std::path::PathBuf),
    /// Split sparse VMDK (twoGbMaxExtentSparse) with multiple extent files
    SplitSparse(Vec<Extent>, std::path::PathBuf),
}

/// Inspect a source disk and classify its layout without reading disk data.
fn detect_disk_type(vmdk_path: &Path, vmx_dir: &Path) -> Result<(DiskType, u64)> {
    if is_sparse_vmdk(vmdk_path)? {
        // Sparse VMDK - the file itself contains the data
        let sparse_reader = SparseVmdkReader::open(vmdk_path)?;
        let capacity = sparse_reader.capacity();
        Ok((
            DiskType::MonolithicSparse(vmdk_path.to_path_buf()),
            capacity,
        ))
    } else {
        // Text descriptor - parse it to find the data file(s)
        let descriptor_content =
            fs::read_to_string(vmdk_path).map_err(|e| Error::io(e, vmdk_path))?;
        let descriptor = parse_descriptor(&descriptor_content)?;
        let capacity = descriptor.disk_size_bytes();

        // Check for flat extent first (monolithicFlat, twoGbMaxExtentFlat)
        if let Some(flat_extent) = descriptor
            .extents
            .iter()
            .find(|e| e.extent_type == ExtentType::Flat)
        {
            let flat_path = vmx_dir.join(&flat_extent.filename);
            Ok((DiskType::Flat(flat_path), capacity))
        } else {
            // Check for sparse extents (twoGbMaxExtentSparse, etc.)
            let sparse_extents: Vec<Extent> = descriptor
                .extents
                .iter()
                .filter(|e| e.extent_type == ExtentType::Sparse)
                .cloned()
                .collect();

            if !sparse_extents.is_empty() {
                Ok((
                    DiskType::SplitSparse(sparse_extents, vmx_dir.to_path_buf()),
                    capacity,
                ))
            } else {
                Err(Error::vmdk(
                    "No supported extent type found in VMDK descriptor (expected FLAT or SPARSE)",
                ))
            }
        }
    }
}

/// Export a VMware VM to OVA format.
///
/// This is the main entry point for the export process. It:
/// 1. Parses the VMX file to get VM configuration
/// 2. Creates the OVA archive
/// 3. For each disk:
///    - Reads the VMDK descriptor
///    - Finds and reads the flat extent
///    - Compresses the data using the parallel pipeline
///    - Writes a streamOptimized VMDK to the OVA
/// 4. Generates and adds the OVF descriptor
/// 5. Finalizes the OVA with manifest
///
/// # Arguments
///
/// * `vmx_path` - Path to the VMX file.
/// * `output_path` - Path for the output OVA file.
/// * `options` - Export options (compression level, chunk size, etc.).
/// * `progress_callback` - Optional callback for progress updates.
///
/// # Returns
///
/// `Ok(())` on success, or an error if export fails.
///
/// # Example
///
/// ```no_run
/// use ovatool_core::export::{export_vm, ExportOptions, ExportProgress};
/// use std::path::Path;
///
/// let vmx_path = Path::new("/path/to/vm.vmx");
/// let output_path = Path::new("/path/to/output.ova");
/// let options = ExportOptions::default();
///
/// // With progress callback
/// export_vm(vmx_path, output_path, options, Some(Box::new(|progress: ExportProgress| {
///     println!("Phase: {:?}, Progress: {:.1}%", progress.phase, progress.percent_complete());
/// }))).unwrap();
/// ```
pub fn export_vm(
    vmx_path: &Path,
    output_path: &Path,
    options: ExportOptions,
    progress_callback: Option<ProgressCallback>,
) -> Result<()> {
    // Helper to call progress callback if provided
    let report_progress = |progress: ExportProgress| {
        if let Some(ref callback) = progress_callback {
            callback(progress);
        }
    };

    // Phase 1: Parsing
    let config = parse_vmx(vmx_path)?;
    let vmx_dir = vmx_path
        .parent()
        .ok_or_else(|| Error::vmx_parse("VMX path has no parent directory"))?;

    // Calculate total disk size for progress tracking
    let total_disk_size = calculate_total_disk_size(&config, vmx_dir)?;
    let total_disks = config.disks.len();

    let mut progress = ExportProgress::new(ExportPhase::Parsing, total_disk_size, total_disks);
    report_progress(progress.clone());

    // Create the pipeline for parallel compression
    let pipeline_config =
        PipelineConfig::new(options.chunk_size, options.compression, options.num_threads);
    let pipeline = Pipeline::new(pipeline_config);
    let compression_level = pipeline.compression_level();

    // Create output file and OVA writer
    let output_file = File::create(output_path).map_err(|e| Error::io(e, output_path))?;
    let mut ova_writer = OvaWriter::new(output_file)?;

    // The .ovf must be the first entry of the OVA, so every disk's layout
    // and capacity is detected before any archive bytes are written; only
    // the compressed sizes stay unknown until streaming ends.
    let mut plans: Vec<(String, DiskType, u64)> = Vec::new();
    for disk_config in &config.disks {
        let vmdk_path = vmx_dir.join(&disk_config.file_name);
        let (disk_type, capacity_bytes) = detect_disk_type(&vmdk_path, vmx_dir)?;
        plans.push((disk_config.file_name.clone(), disk_type, capacity_bytes));
    }

    // OVF descriptor goes first (OVA requirement): written with fixed-width
    // zero placeholders for the compressed sizes and rewritten in place
    // once streaming is done.
    let ovf_builder = OvfBuilder::new(&config);
    let pending_infos: Vec<DiskInfo> = plans
        .iter()
        .enumerate()
        .map(|(i, (_, _, capacity))| DiskInfo {
            id: format!("vmdisk{}", i + 1),
            file_ref: format!("file{}", i + 1),
            capacity_bytes: *capacity,
            file_size_bytes: 0,
        })
        .collect();
    let ovf_filename = format!("{}.ovf", sanitize_filename(&config.display_name));
    let placeholder_xml = ovf_builder.build_with_placeholder_sizes(&pending_infos)?;
    ova_writer.add_file(&ovf_filename, placeholder_xml.as_bytes())?;

    let mut disk_infos: Vec<DiskInfo> = Vec::new();

    for (disk_index, (output_filename, disk_type, capacity_bytes)) in plans.into_iter().enumerate()
    {
        progress.phase = ExportPhase::Compressing;
        progress.current_disk = disk_index + 1;
        report_progress(progress.clone());

        // Stream the disk data grain-by-grain into the OVA, compressing in
        // parallel with a bounded in-flight window.
        let mut stream_entry = ova_writer.add_file_streaming_unsized(&output_filename)?;
        let mut vmdk_writer = StreamVmdkWriter::new(&mut stream_entry, capacity_bytes)?;

        match disk_type {
            DiskType::MonolithicSparse(path) => {
                stream_sparse_disk(
                    &path,
                    &mut vmdk_writer,
                    &pipeline,
                    compression_level,
                    &mut progress,
                    &progress_callback,
                )?;
            }
            DiskType::Flat(path) => {
                stream_flat_disk(
                    &path,
                    &mut vmdk_writer,
                    &pipeline,
                    compression_level,
                    &mut progress,
                    &progress_callback,
                )?;
            }
            DiskType::SplitSparse(extents, base_dir) => {
                stream_split_sparse_disk(
                    &extents,
                    &base_dir,
                    &mut vmdk_writer,
                    &pipeline,
                    compression_level,
                    &mut progress,
                    &progress_callback,
                )?;
            }
        }

        // Finish the stream VMDK (grain tables, directory, footer), then close
        // the OVA entry (patches the TAR size and records the manifest hash).
        vmdk_writer.finish()?;
        let written = stream_entry.finish()?;

        // Track disk info for OVF
        disk_infos.push(DiskInfo {
            id: format!("vmdisk{}", disk_index + 1),
            file_ref: format!("file{}", disk_index + 1),
            capacity_bytes,
            file_size_bytes: written,
        });
    }

    // Phase 3: disks were streamed into the OVA during compression
    progress.phase = ExportPhase::Writing;
    report_progress(progress.clone());

    // Phase 4: rebuild the OVF descriptor with the streamed sizes and
    // rewrite the reserved first entry in place
    progress.phase = ExportPhase::Finalizing;
    report_progress(progress.clone());

    let ovf_xml = ovf_builder.build(&disk_infos)?;
    ova_writer.rewrite_file(&ovf_filename, ovf_xml.as_bytes())?;

    // Finish the OVA (writes manifest and end marker)
    ova_writer.finish()?;

    // Phase 5: Complete
    progress.phase = ExportPhase::Complete;
    progress.bytes_processed = progress.bytes_total;
    report_progress(progress);

    Ok(())
}

/// Raw grain size of streamOptimized output (128 sectors = 64 KB).
const OUTPUT_GRAIN_SIZE: u64 = DEFAULT_GRAIN_SIZE * SECTOR_SIZE;

/// Groups a grain stream into batches for the parallel pipeline, padding the
/// final grain to full grain size when the source is not grain-aligned.
struct GrainBatcher<I: Iterator<Item = Result<Vec<u8>>>> {
    grains: I,
    grains_per_batch: usize,
    grain_size: usize,
    done: bool,
}

impl<I: Iterator<Item = Result<Vec<u8>>>> GrainBatcher<I> {
    fn new(grains: I, grains_per_batch: usize, grain_size: usize) -> Self {
        Self {
            grains,
            grains_per_batch: grains_per_batch.max(1),
            grain_size,
            done: false,
        }
    }
}

impl<I: Iterator<Item = Result<Vec<u8>>>> Iterator for GrainBatcher<I> {
    type Item = Result<Vec<Vec<u8>>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let mut batch: Vec<Vec<u8>> = Vec::with_capacity(self.grains_per_batch);
        let mut source_error: Option<Error> = None;
        while batch.len() < self.grains_per_batch {
            match self.grains.next() {
                Some(Ok(mut grain)) => {
                    if grain.len() < self.grain_size {
                        // Only the final grain can be short; zero-pad it so
                        // every compressed grain decompresses to full size.
                        grain.resize(self.grain_size, 0);
                    }
                    batch.push(grain);
                }
                Some(Err(e)) => {
                    source_error = Some(e);
                    break;
                }
                None => {
                    self.done = true;
                    break;
                }
            }
        }
        if batch.is_empty() {
            self.done = true;
            return source_error.map(Err);
        }
        if let Some(e) = source_error {
            self.done = true;
            return Some(Err(e));
        }
        Some(Ok(batch))
    }
}

/// Reads a flat extent file as a lazy stream of grain-sized chunks.
///
/// Uses bounded buffered reads instead of a memory map: touched pages of a
/// mapped view stay resident in the process working set until trimmed, so
/// reading a large disk through one balloons physical memory. Buffered reads
/// leave paging to the OS cache manager and keep the process footprint flat.
struct FlatGrainReader {
    file: BufReader<File>,
    path: PathBuf,
    remaining: u64,
    grain_size: usize,
}

impl FlatGrainReader {
    fn open(path: &Path) -> Result<Self> {
        let file = File::open(path).map_err(|e| Error::io(e, path))?;
        let size = file.metadata().map_err(|e| Error::io(e, path))?.len();
        Ok(Self {
            file: BufReader::with_capacity(READ_BUFFER_SIZE, file),
            path: path.to_path_buf(),
            remaining: size,
            grain_size: OUTPUT_GRAIN_SIZE as usize,
        })
    }
}

impl Iterator for FlatGrainReader {
    type Item = Result<Vec<u8>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        let len = self.remaining.min(self.grain_size as u64) as usize;
        let mut grain = vec![0u8; len];
        if let Err(e) = self.file.read_exact(&mut grain) {
            return Some(Err(Error::io(e, &self.path)));
        }
        self.remaining -= len as u64;
        Some(Ok(grain))
    }
}

/// Runs the bounded parallel compression pipeline over grain batches and
/// writes compressed grains to the streamOptimized VMDK writer in order.
fn run_grain_stream<I, S>(
    grains: I,
    writer: &mut StreamVmdkWriter<S>,
    pipeline: &Pipeline,
    compression_level: u32,
    progress: &mut ExportProgress,
    progress_callback: &Option<ProgressCallback>,
) -> Result<()>
where
    I: Iterator<Item = Result<Vec<u8>>> + Send,
    S: Write,
{
    let grains_per_batch = (pipeline.chunk_size() / OUTPUT_GRAIN_SIZE as usize).max(1);
    let batches = GrainBatcher::new(grains, grains_per_batch, OUTPUT_GRAIN_SIZE as usize);

    pipeline.stream_chunks(
        batches,
        |_idx, batch: Vec<Vec<u8>>| -> Result<Vec<Vec<u8>>> {
            batch
                .iter()
                .map(|grain| compress_grain(grain, compression_level))
                .collect()
        },
        |batch_index, compressed: Vec<Vec<u8>>| {
            let first_grain = batch_index as u64 * grains_per_batch as u64;
            for (offset, grain) in compressed.iter().enumerate() {
                let lba = (first_grain + offset as u64) * DEFAULT_GRAIN_SIZE;
                writer.write_grain(lba, grain)?;
            }

            // Cap at bytes_total: the zero-padded final grain would overshoot
            // when the capacity is not grain-aligned.
            let raw_end = (first_grain + compressed.len() as u64) * OUTPUT_GRAIN_SIZE;
            progress.bytes_processed = raw_end.min(progress.bytes_total);
            if let Some(callback) = progress_callback {
                callback(progress.clone());
            }
            Ok(())
        },
    )
}

/// Rejects source grain sizes that do not match the streamOptimized output
/// grain size; a mismatch cannot be mapped onto the output grain tables.
fn check_grain_size(grain_size_bytes: u64, path: &Path) -> Result<()> {
    if grain_size_bytes != OUTPUT_GRAIN_SIZE {
        return Err(Error::vmdk(format!(
            "Unsupported grain size {} bytes in '{}' (expected {} bytes)",
            grain_size_bytes,
            path.display(),
            OUTPUT_GRAIN_SIZE
        )));
    }
    Ok(())
}

/// Streams a flat (preallocated) extent disk grain-by-grain into the writer.
fn stream_flat_disk<S: Write>(
    flat_path: &Path,
    writer: &mut StreamVmdkWriter<S>,
    pipeline: &Pipeline,
    compression_level: u32,
    progress: &mut ExportProgress,
    progress_callback: &Option<ProgressCallback>,
) -> Result<()> {
    let grains = FlatGrainReader::open(flat_path)?;
    run_grain_stream(
        grains,
        writer,
        pipeline,
        compression_level,
        progress,
        progress_callback,
    )
}

/// Streams a monolithic sparse VMDK grain-by-grain into the writer.
fn stream_sparse_disk<S: Write>(
    sparse_path: &Path,
    writer: &mut StreamVmdkWriter<S>,
    pipeline: &Pipeline,
    compression_level: u32,
    progress: &mut ExportProgress,
    progress_callback: &Option<ProgressCallback>,
) -> Result<()> {
    let reader = SparseVmdkReader::open(sparse_path)?;
    check_grain_size(reader.grain_size_bytes(), sparse_path)?;
    run_grain_stream(
        reader.grains(),
        writer,
        pipeline,
        compression_level,
        progress,
        progress_callback,
    )
}

/// Streams a split sparse VMDK (twoGbMaxExtentSparse) grain-by-grain, chaining
/// the grains of all extents in order.
fn stream_split_sparse_disk<S: Write>(
    extents: &[Extent],
    base_dir: &Path,
    writer: &mut StreamVmdkWriter<S>,
    pipeline: &Pipeline,
    compression_level: u32,
    progress: &mut ExportProgress,
    progress_callback: &Option<ProgressCallback>,
) -> Result<()> {
    let mut readers = Vec::with_capacity(extents.len());
    for extent in extents {
        let extent_path = base_dir.join(&extent.filename);
        let reader = SparseVmdkReader::open(&extent_path)?;
        check_grain_size(reader.grain_size_bytes(), &extent_path)?;
        readers.push(reader);
    }

    // Chained view over all extents; the readers outlive the stream below.
    let grains = readers.iter().flat_map(|reader| reader.grains());
    run_grain_stream(
        grains,
        writer,
        pipeline,
        compression_level,
        progress,
        progress_callback,
    )
}
/// Calculate total disk size from VMX config.
fn calculate_total_disk_size(config: &VmxConfig, vmx_dir: &Path) -> Result<u64> {
    let mut total = 0u64;

    for disk_config in &config.disks {
        let vmdk_path = vmx_dir.join(&disk_config.file_name);

        if vmdk_path.exists() {
            // Check if this is a sparse VMDK or a text descriptor
            if is_sparse_vmdk(&vmdk_path)? {
                // Sparse VMDK - use the virtual capacity
                let sparse_reader = SparseVmdkReader::open(&vmdk_path)?;
                total += sparse_reader.capacity();
            } else {
                // Text descriptor
                let content =
                    fs::read_to_string(&vmdk_path).map_err(|e| Error::io(e, &vmdk_path))?;
                let descriptor = parse_descriptor(&content)?;

                // Try flat extent first
                if let Some(flat_extent) = descriptor
                    .extents
                    .iter()
                    .find(|e| e.extent_type == ExtentType::Flat)
                {
                    let flat_path = vmx_dir.join(&flat_extent.filename);
                    if flat_path.exists() {
                        let metadata =
                            fs::metadata(&flat_path).map_err(|e| Error::io(e, &flat_path))?;
                        total += metadata.len();
                    }
                } else {
                    // Try sparse extents (split sparse VMDK)
                    for extent in descriptor
                        .extents
                        .iter()
                        .filter(|e| e.extent_type == ExtentType::Sparse)
                    {
                        let extent_path = vmx_dir.join(&extent.filename);
                        if extent_path.exists() {
                            let metadata = fs::metadata(&extent_path)
                                .map_err(|e| Error::io(e, &extent_path))?;
                            total += metadata.len();
                        }
                    }
                }
            }
        }
    }

    Ok(total)
}

/// Sanitize a filename by removing or replacing invalid characters.
fn sanitize_filename(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '_' || c == '-' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_export_options_default() {
        let options = ExportOptions::default();
        assert_eq!(options.compression, CompressionLevel::Balanced);
        assert_eq!(options.chunk_size, DEFAULT_CHUNK_SIZE);
        assert_eq!(options.num_threads, 0);
    }

    #[test]
    fn test_export_options_fast() {
        let options = ExportOptions::fast();
        assert_eq!(options.compression, CompressionLevel::Fast);
    }

    #[test]
    fn test_export_options_max_compression() {
        let options = ExportOptions::max_compression();
        assert_eq!(options.compression, CompressionLevel::Max);
    }

    #[test]
    fn test_export_options_new() {
        let options = ExportOptions::new(CompressionLevel::Max, 1024 * 1024, 4);
        assert_eq!(options.compression, CompressionLevel::Max);
        assert_eq!(options.chunk_size, 1024 * 1024);
        assert_eq!(options.num_threads, 4);
    }

    #[test]
    fn test_export_phase_display() {
        assert_eq!(format!("{}", ExportPhase::Parsing), "Parsing");
        assert_eq!(format!("{}", ExportPhase::Compressing), "Compressing");
        assert_eq!(format!("{}", ExportPhase::Writing), "Writing");
        assert_eq!(format!("{}", ExportPhase::Finalizing), "Finalizing");
        assert_eq!(format!("{}", ExportPhase::Complete), "Complete");
    }

    #[test]
    fn test_export_progress_new() {
        let progress = ExportProgress::new(ExportPhase::Parsing, 1000, 2);
        assert_eq!(progress.phase, ExportPhase::Parsing);
        assert_eq!(progress.bytes_processed, 0);
        assert_eq!(progress.bytes_total, 1000);
        assert_eq!(progress.current_disk, 0);
        assert_eq!(progress.total_disks, 2);
    }

    #[test]
    fn test_export_progress_percent_complete() {
        let mut progress = ExportProgress::new(ExportPhase::Compressing, 1000, 1);
        assert_eq!(progress.percent_complete(), 0.0);

        progress.bytes_processed = 500;
        assert_eq!(progress.percent_complete(), 50.0);

        progress.bytes_processed = 1000;
        assert_eq!(progress.percent_complete(), 100.0);
    }

    #[test]
    fn test_export_progress_percent_complete_zero_total() {
        let progress = ExportProgress::new(ExportPhase::Parsing, 0, 0);
        assert_eq!(progress.percent_complete(), 0.0);

        let complete = ExportProgress {
            phase: ExportPhase::Complete,
            bytes_processed: 0,
            bytes_total: 0,
            current_disk: 0,
            total_disks: 0,
        };
        assert_eq!(complete.percent_complete(), 100.0);
    }

    #[test]
    fn test_disk_detail() {
        let detail = DiskDetail {
            filename: "disk.vmdk".to_string(),
            size_bytes: 10 * 1024 * 1024 * 1024,
            create_type: "monolithicFlat".to_string(),
        };
        assert_eq!(detail.filename, "disk.vmdk");
        assert_eq!(detail.size_bytes, 10 * 1024 * 1024 * 1024);
        assert_eq!(detail.create_type, "monolithicFlat");
    }

    #[test]
    fn test_vm_info() {
        let info = VmInfo {
            name: "TestVM".to_string(),
            guest_os: "ubuntu-64".to_string(),
            memory_mb: 4096,
            cpus: 2,
            disks: vec![DiskDetail {
                filename: "disk.vmdk".to_string(),
                size_bytes: 10 * 1024 * 1024 * 1024,
                create_type: "monolithicFlat".to_string(),
            }],
            total_disk_size: 10 * 1024 * 1024 * 1024,
        };
        assert_eq!(info.name, "TestVM");
        assert_eq!(info.guest_os, "ubuntu-64");
        assert_eq!(info.memory_mb, 4096);
        assert_eq!(info.cpus, 2);
        assert_eq!(info.disks.len(), 1);
        assert_eq!(info.total_disk_size, 10 * 1024 * 1024 * 1024);
    }

    #[test]
    fn test_sanitize_filename() {
        assert_eq!(sanitize_filename("TestVM"), "TestVM");
        assert_eq!(sanitize_filename("Test VM"), "Test_VM");
        assert_eq!(sanitize_filename("VM<>123"), "VM__123");
        assert_eq!(sanitize_filename("my-vm_01.old"), "my-vm_01.old");
        assert_eq!(sanitize_filename("a/b\\c:d"), "a_b_c_d");
    }

    #[test]
    fn test_default_chunk_size() {
        assert_eq!(DEFAULT_CHUNK_SIZE, 16 * 1024 * 1024);
    }
}
