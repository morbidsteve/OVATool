//! Integration tests for the parallel processing pipeline.

use ovatool_core::pipeline::{
    CompressionLevel, Pipeline, PipelineConfig, PipelineProgress, ProgressTracker,
};

/// Runs `processor` over `chunks` through the streaming pipeline and
/// collects the ordered results.
fn collect_results<P, T>(
    pipeline: &Pipeline,
    chunks: Vec<Vec<u8>>,
    processor: P,
) -> ovatool_core::Result<Vec<T>>
where
    P: Fn(usize, Vec<u8>) -> Result<T, ovatool_core::Error> + Send + Sync,
    T: Send,
{
    let mut results = Vec::new();
    pipeline.stream_chunks(chunks.into_iter().map(Ok), processor, |_idx, value| {
        results.push(value);
        Ok(())
    })?;
    Ok(results)
}

#[test]
fn test_pipeline_processes_chunks() {
    // Process 4 chunks, verify all processed and count matches
    let pipeline = Pipeline::default();
    let chunks: Vec<Vec<u8>> = vec![
        vec![1, 2, 3, 4],
        vec![5, 6, 7, 8],
        vec![9, 10, 11, 12],
        vec![13, 14, 15, 16],
    ];

    let results: Vec<u32> = collect_results(&pipeline, chunks, |_idx, data| {
        // Sum all bytes in the chunk
        let sum: u32 = data.iter().map(|&b| b as u32).sum();
        Ok(sum)
    })
    .expect("Processing should succeed");

    // Verify all chunks were processed
    assert_eq!(results.len(), 4, "Should have 4 results");

    // Verify the sums are correct (order preserved)
    assert_eq!(results[0], 1 + 2 + 3 + 4);
    assert_eq!(results[1], 5 + 6 + 7 + 8);
    assert_eq!(results[2], 9 + 10 + 11 + 12);
    assert_eq!(results[3], 13 + 14 + 15 + 16);
}

#[test]
fn test_pipeline_preserves_order() {
    // Process 10 chunks with index markers, verify output order matches input
    let pipeline = Pipeline::default();

    // Create chunks where each chunk contains its index as the first byte
    let chunks: Vec<Vec<u8>> = (0..10)
        .map(|i| {
            let mut chunk = vec![i as u8]; // Index marker
            chunk.extend(vec![0u8; 99]); // Padding to make 100 bytes
            chunk
        })
        .collect();

    let results: Vec<u8> = collect_results(&pipeline, chunks, |idx, data| {
        // Verify the chunk data matches the expected index
        assert_eq!(
            data[0], idx as u8,
            "Chunk data should match its original index"
        );
        // Return the index marker from the data
        Ok(data[0])
    })
    .expect("Processing should succeed");

    // Verify all 10 chunks were processed
    assert_eq!(results.len(), 10, "Should have 10 results");

    // Verify the order is preserved - each result should match its position
    for (expected_idx, &actual_value) in results.iter().enumerate() {
        assert_eq!(
            actual_value, expected_idx as u8,
            "Result at position {} should be {}, but got {}",
            expected_idx, expected_idx, actual_value
        );
    }
}

#[test]
fn test_compression_level_variants() {
    assert_eq!(CompressionLevel::Fast.to_zlib_level(), 1);
    assert_eq!(CompressionLevel::Balanced.to_zlib_level(), 6);
    assert_eq!(CompressionLevel::Max.to_zlib_level(), 9);
}

#[test]
fn test_pipeline_config_accessors() {
    let config = PipelineConfig::new(65536, CompressionLevel::Max, 4);
    let pipeline = Pipeline::new(config);

    assert_eq!(pipeline.chunk_size(), 65536);
    assert_eq!(pipeline.compression_level(), 9);
}

#[test]
fn test_progress_tracking_integration() {
    let config = PipelineConfig::new(1024, CompressionLevel::Balanced, 2);
    let pipeline = Pipeline::new(config);
    let tracker = ProgressTracker::new(5, 500);

    let chunks: Vec<Vec<u8>> = vec![
        vec![0; 100],
        vec![0; 100],
        vec![0; 100],
        vec![0; 100],
        vec![0; 100],
    ];

    let mut count = 0usize;
    pipeline
        .stream_chunks(
            chunks.into_iter().map(Ok),
            |_idx, data| {
                // Simulate compression: output is half the input size
                let compressed_size = (data.len() / 2) as u64;
                Ok((data.len() as u64, compressed_size))
            },
            |_idx, (input_len, output_len)| {
                tracker.update(input_len, output_len);
                count += 1;
                Ok(())
            },
        )
        .expect("Processing should succeed");

    assert_eq!(count, 5);
    assert!(tracker.is_complete());

    let progress = tracker.snapshot();
    assert_eq!(progress.total_chunks, 5);
    assert_eq!(progress.processed_chunks, 5);
    assert_eq!(progress.total_bytes, 500);
    assert_eq!(progress.processed_bytes, 500);
    assert_eq!(progress.compressed_bytes, 250);
    assert_eq!(progress.percent_complete(), 100.0);
    assert_eq!(progress.compression_ratio(), 0.5);
}

#[test]
fn test_pipeline_progress_methods() {
    let mut progress = PipelineProgress::new(100, 10000);

    // Initially 0%
    assert_eq!(progress.percent_complete(), 0.0);
    assert_eq!(progress.compression_ratio(), 1.0); // No bytes processed

    // After processing 50 chunks
    progress.processed_chunks = 50;
    progress.processed_bytes = 5000;
    progress.compressed_bytes = 2500;

    assert_eq!(progress.percent_complete(), 50.0);
    assert_eq!(progress.compression_ratio(), 0.5);

    // After processing all chunks
    progress.processed_chunks = 100;
    progress.processed_bytes = 10000;
    progress.compressed_bytes = 4000;

    assert_eq!(progress.percent_complete(), 100.0);
    assert_eq!(progress.compression_ratio(), 0.4);
}

#[test]
fn test_parallel_processing_with_multiple_threads() {
    // Test with explicit thread count
    let config = PipelineConfig::new(1024, CompressionLevel::Fast, 4);
    let pipeline = Pipeline::new(config);

    // Create 100 chunks to ensure parallel processing
    let chunks: Vec<Vec<u8>> = (0..100).map(|i| vec![i as u8; 10]).collect();

    let results: Vec<u8> = collect_results(&pipeline, chunks, |_idx, data| Ok(data[0]))
        .expect("Processing should succeed");

    assert_eq!(results.len(), 100);

    // Verify order is still preserved even with parallel processing
    for (i, &val) in results.iter().enumerate() {
        assert_eq!(val, i as u8);
    }
}

#[test]
fn test_empty_chunks() {
    let pipeline = Pipeline::default();
    let chunks: Vec<Vec<u8>> = vec![];

    let results: Vec<u8> = collect_results(&pipeline, chunks, |_idx, _data| Ok(0u8))
        .expect("Empty processing should succeed");

    assert!(results.is_empty());
}

#[test]
fn test_error_handling() {
    let pipeline = Pipeline::default();
    let chunks: Vec<Vec<u8>> = vec![vec![1], vec![2], vec![3]];

    let result: ovatool_core::Result<Vec<u8>> = collect_results(&pipeline, chunks, |idx, _data| {
        if idx == 1 {
            Err(ovatool_core::Error::pipeline("intentional test error"))
        } else {
            Ok(0)
        }
    });

    assert!(result.is_err());
    let err_msg = result.unwrap_err().to_string();
    assert!(err_msg.contains("intentional test error"));
}

// =============================================================================
// Streaming pipeline tests
// =============================================================================

#[test]
fn test_stream_chunks_preserves_order() {
    let pipeline = Pipeline::default();

    let source = (0..200usize).map(|i| Ok(vec![i as u8; 8]));

    let mut delivered = Vec::new();
    pipeline
        .stream_chunks(
            source,
            |_idx, chunk| Ok(chunk[0] as usize),
            |idx, value| {
                delivered.push((idx, value));
                Ok(())
            },
        )
        .expect("stream should succeed");

    assert_eq!(delivered.len(), 200);
    for (expected, &(idx, value)) in delivered.iter().enumerate() {
        assert_eq!(idx, expected, "sink indices must arrive in source order");
        assert_eq!(value, expected, "values must match their source position");
    }
}

#[test]
fn test_stream_chunks_bounds_in_flight_chunks() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let workers = 2usize;
    let config = PipelineConfig::new(1024, CompressionLevel::Balanced, workers);
    let pipeline = Pipeline::new(config);

    // Everything in flight is capped by the bounded work queue (workers + 2)
    // and the bounded result queue (workers + 2), each plus items held by
    // workers, mid-send by the producer, and the sink's reorder buffer.
    let window = workers + 2;
    let max_allowed = 3 * window + 3 * workers + 4;

    let total = 4000usize;
    let pulled = Arc::new(AtomicUsize::new(0));
    let sunk = Arc::new(AtomicUsize::new(0));
    let max_in_flight = Arc::new(AtomicUsize::new(0));

    let pulled_source = Arc::clone(&pulled);
    let source = (0..total).map(move |i| {
        pulled_source.fetch_add(1, Ordering::SeqCst);
        Ok(vec![i as u8; 16])
    });

    let pulled_worker = Arc::clone(&pulled);
    let sunk_worker = Arc::clone(&sunk);
    let max_worker = Arc::clone(&max_in_flight);

    pipeline
        .stream_chunks(
            source,
            move |_idx, chunk| {
                std::thread::sleep(std::time::Duration::from_micros(50));
                let in_flight =
                    pulled_worker.load(Ordering::SeqCst) - sunk_worker.load(Ordering::SeqCst);
                max_worker.fetch_max(in_flight, Ordering::SeqCst);
                Ok(chunk.len())
            },
            |_idx, _len| {
                sunk.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
        .expect("stream should succeed");

    assert_eq!(pulled.load(Ordering::SeqCst), total);
    assert_eq!(sunk.load(Ordering::SeqCst), total);
    let max = max_in_flight.load(Ordering::SeqCst);
    assert!(
        max <= max_allowed,
        "unbounded accumulation: {} chunks in flight, expected at most {}",
        max,
        max_allowed
    );
}

#[test]
fn test_stream_chunks_propagates_processor_error() {
    let pipeline = Pipeline::default();
    let source = (0..10usize).map(|i| Ok(vec![i as u8; 4]));

    let result: ovatool_core::Result<()> = pipeline.stream_chunks(
        source,
        |idx, _chunk| {
            if idx == 3 {
                Err(ovatool_core::Error::pipeline("processor failure"))
            } else {
                Ok(())
            }
        },
        |_idx, _value: ()| Ok(()),
    );

    let err = result.expect_err("processor error should propagate");
    assert!(err.to_string().contains("processor failure"));
}

#[test]
fn test_stream_chunks_propagates_source_error() {
    let pipeline = Pipeline::default();
    let source = (0..10usize).map(|i| {
        if i == 5 {
            Err(ovatool_core::Error::pipeline("source failure"))
        } else {
            Ok(vec![i as u8; 4])
        }
    });

    let result: ovatool_core::Result<()> =
        pipeline.stream_chunks(source, |_idx, _chunk| Ok(()), |_idx, _value: ()| Ok(()));

    let err = result.expect_err("source error should propagate");
    assert!(err.to_string().contains("source failure"));
}

#[test]
fn test_stream_chunks_propagates_sink_error() {
    let pipeline = Pipeline::default();
    let source = (0..10usize).map(|i| Ok(vec![i as u8; 4]));

    let result: ovatool_core::Result<()> = pipeline.stream_chunks(
        source,
        |_idx, _chunk| Ok(()),
        |idx, _value: ()| {
            if idx == 2 {
                Err(ovatool_core::Error::pipeline("sink failure"))
            } else {
                Ok(())
            }
        },
    );

    let err = result.expect_err("sink error should propagate");
    assert!(err.to_string().contains("sink failure"));
}
