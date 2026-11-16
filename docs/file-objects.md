# File object queries

Use a full repository file blob ID to query a file independently of its path or
revision:

```text
kk file size <ID>
kk file content <ID>
```

`size` prints the decimal byte count and a newline. `content` writes the exact
content bytes, including binary data, without adding a newline. Neither command
snapshots working files or downloads LFS objects.

Both commands recognize valid Git LFS pointers by their blob contents. For LFS,
the ID is the pointer blob's repository ID, not the payload's SHA-256. Size is
the payload size declared in the pointer; it remains available when the payload
is missing. Reading content requires a local payload and verifies its size and
SHA-256 before returning it. Missing or corrupt payloads and unsupported LFS
extensions are errors, with no fallback to pointer text. Malformed pointers are
ordinary file contents. Sizes and contents do not apply working-copy line-ending
conversions.

The reusable Rust API is `jj_lib::file_object::FileObject`:

- `FileObject::load(Arc<Store>, FileId)` asynchronously validates the blob and
  recognizes any LFS pointer. It reads only the object header and, for small
  blobs, the potential pointer contents.
- `size()` returns the logical size as `u64`; `is_lfs()` reports pointer
  recognition. Neither accesses the LFS payload.
- `read()` asynchronously returns an `AsyncRead` reader for logical content.
  LFS payload verification scans the cached file before returning a reader.
  Ordinary blobs use the existing backend reader, which may buffer the blob.
- `FileObjectError` preserves backend errors and identifies missing LFS payloads,
  unsupported extensions, and I/O or payload verification failures.

The lower-level `Store::read_file()` and `GitBackend::file_size()` operate on
raw blob contents. Existing `kk file show` and `kk debug object file` retain
their existing behavior.
