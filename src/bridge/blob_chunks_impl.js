// ext:bridge_ext/blob_chunks_impl.js -- readChunks / writeChunks lazy helpers
// (REQ-U5, v0.1.151 P2). Streaming loops over the blob globals: readRange on the
// read side, putStreamOpen/Chunk/Finish on the write side. Loaded on first use
// via core.createLazyLoader -- never part of the static bootstrap graph. All
// calls ride globalThis.blob (the "default" backend). Both helpers are async:
// every blob op behind them is an async op (returns a promise).

// Read block size default. The write side has no clamp here ON PURPOSE: a block
// over 8MiB throws the op's frozen message verbatim
// ("blob put_stream_chunk: chunk exceeds 8MiB limit") -- that error IS the
// boundary, writeChunks never swallows or re-shapes it.
const DEFAULT_READ_CHUNK_BYTES = 4 * 1024 * 1024;

// readChunks(key, opts?) -> async iterator ({next() -> {done, value}}, usable
// with `for await`). Each value is one blob.readRange block of opts.chunkBytes
// (default 4MiB). A short read (< chunkBytes) still yields that block and the
// NEXT call reports done; a read past the end (empty block) reports done
// immediately, so exact multiples of chunkBytes terminate cleanly.
export async function* readChunks(key, opts) {
  const chunkBytes =
    opts && opts.chunkBytes !== undefined ? opts.chunkBytes : DEFAULT_READ_CHUNK_BYTES;
  let offset = 0;
  for (;;) {
    const value = await globalThis.blob.readRange(String(key), offset, chunkBytes);
    if (!value || value.length === 0) {
      return;
    }
    yield value;
    if (value.length < chunkBytes) {
      return;
    }
    offset += value.length;
  }
}

// writeChunks(key, chunks, opts?) -> Promise<{bytes}>. chunks is any sync or
// async iterable of Uint8Array blocks (`for await` consumes both; an async
// function* producer keeps only one block alive at a time). Opens one streaming
// upload, appends every block, commits on success and returns the byte count.
// Any failure aborts the upload (temp cleanup; the finalized object is never
// clobbered) and rethrows the original error untouched.
export async function writeChunks(key, chunks, opts) {
  const uploadId = await globalThis.blob.putStreamOpen(
    String(key),
    opts && opts.contentType !== undefined ? String(opts.contentType) : null,
  );
  let bytes = 0;
  try {
    for await (const chunk of chunks) {
      await globalThis.blob.putStreamChunk(uploadId, chunk);
      bytes += chunk.length;
    }
    await globalThis.blob.putStreamFinish(uploadId);
  } catch (e) {
    try {
      await globalThis.blob.putStreamAbort(uploadId);
    } catch (_) {
      // best effort: cleanup of the half-written temp file must not mask the
      // original error
    }
    throw e;
  }
  return { bytes };
}
