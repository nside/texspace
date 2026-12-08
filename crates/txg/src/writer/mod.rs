//! Builders for pure TXG v4 immutable router (`TXGR\x04`) and shard (`TXGS\x04`) archives.

mod pip;
mod router;
mod shard;

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;

use crate::codec::{BlockRef, Compression, compress_block};

pub use router::{RouterWriteStats, write_router_txg};
pub use shard::{
    ShardInputAddr, ShardInputAttr, ShardInputEntity, ShardWriteStats, write_shard_txg,
};

pub(super) fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Compress `raw`, append it to `data_buf`, and return its relative [`BlockRef`].
pub(super) fn append_compressed_block(
    data_buf: &mut Vec<u8>,
    raw: &[u8],
    compression: Compression,
) -> Result<BlockRef> {
    let comp = compress_block(raw, compression)?;
    let bref = BlockRef {
        offset: data_buf.len() as u64,
        comp_len: comp.len() as u32,
        raw_len: raw.len() as u32,
    };
    data_buf.extend_from_slice(&comp);
    Ok(bref)
}

/// Greedily partition `items` into target-sized raw blocks, compress each into `data_buf`, and
/// collect the resulting fence entries.
pub(super) fn pack_chunked_blocks<T, F>(
    items: &[T],
    target_raw: usize,
    compression: Compression,
    data_buf: &mut Vec<u8>,
    mut est_item: impl FnMut(&T) -> usize,
    mut encode_slice: impl FnMut(&[T], usize, usize) -> Vec<u8>,
    mut make_fence: impl FnMut(&[T], usize, usize, BlockRef) -> F,
) -> Result<Vec<F>> {
    let mut fences: Vec<F> = Vec::new();
    let mut start = 0usize;
    while start < items.len() {
        let mut end = start;
        let mut approx = 0usize;
        while end < items.len() && (end == start || approx < target_raw) {
            approx += est_item(&items[end]);
            end += 1;
        }
        let slice = &items[start..end];
        let raw = encode_slice(slice, start, end);
        let block = append_compressed_block(data_buf, &raw, compression)?;
        fences.push(make_fence(slice, start, end, block));
        start = end;
    }
    Ok(fences)
}

/// Atomically write `(header, root_comp, data_buf)` to `out_path` via a sibling `.txg.tmp` file.
pub(super) fn write_archive_atomic(
    out_path: &Path,
    header_bytes: &[u8],
    root_comp: &[u8],
    data_buf: &[u8],
) -> Result<()> {
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = out_path.with_extension("txg.tmp");
    {
        let mut w = BufWriter::new(File::create(&tmp)?);
        w.write_all(header_bytes)?;
        w.write_all(root_comp)?;
        w.write_all(data_buf)?;
        w.flush()?;
    }
    std::fs::rename(&tmp, out_path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::decompress_block;

    #[test]
    fn pack_chunked_blocks_handles_empty_oversized_exact_boundary_and_many_blocks() {
        let mut buf = Vec::new();
        let empty: Vec<u32> = Vec::new();
        let fences: Vec<(usize, usize, BlockRef)> = pack_chunked_blocks(
            &empty,
            64,
            Compression::None,
            &mut buf,
            |_| 8,
            |sl, _, _| sl.iter().flat_map(|v| v.to_le_bytes()).collect(),
            |_, s, e, b| (s, e, b),
        )
        .unwrap();
        assert!(fences.is_empty());
        assert!(buf.is_empty());

        // Single oversized item (> target_raw) must still make forward progress and emit 1 block.
        let one = [42u32];
        let f1 = pack_chunked_blocks(
            &one,
            4,
            Compression::Deflate,
            &mut buf,
            |_| 999,
            |sl, _, _| sl.iter().flat_map(|v| v.to_le_bytes()).collect(),
            |_, s, e, b| (s, e, b),
        )
        .unwrap();
        assert_eq!(f1.len(), 1);
        assert_eq!((f1[0].0, f1[0].1), (0, 1));
        let dec = decompress_block(
            &buf[f1[0].2.offset as usize..(f1[0].2.offset as usize + f1[0].2.comp_len as usize)],
            Compression::Deflate,
            f1[0].2.raw_len as usize,
        )
        .unwrap();
        assert_eq!(dec, 42u32.to_le_bytes());

        // Exact chunk boundary (2 items * 8 = 16 == target_raw) + >256 blocks (300 blocks = 600 items).
        let items: Vec<u32> = (0..600).collect();
        buf.clear();
        let f300 = pack_chunked_blocks(
            &items,
            16,
            Compression::Lz4,
            &mut buf,
            |_| 8,
            |sl, _, _| sl.iter().flat_map(|v| v.to_le_bytes()).collect(),
            |_, s, e, b| (s, e, b),
        )
        .unwrap();
        assert_eq!(f300.len(), 300);
        assert_eq!(f300.first().map(|x| (x.0, x.1)), Some((0, 2)));
        assert_eq!(f300.last().map(|x| (x.0, x.1)), Some((598, 600)));
        let last_b = f300.last().unwrap().2;
        let last_raw = decompress_block(
            &buf[last_b.offset as usize..(last_b.offset as usize + last_b.comp_len as usize)],
            Compression::Lz4,
            last_b.raw_len as usize,
        )
        .unwrap();
        assert_eq!(last_raw.len(), 8);
        assert_eq!(u32::from_le_bytes(last_raw[0..4].try_into().unwrap()), 598);
        assert_eq!(u32::from_le_bytes(last_raw[4..8].try_into().unwrap()), 599);
    }
}
