# Memory & Thread Safety

## DMA Buffers

All I/O buffers must be DMA-capable (allocated via SPDK):

```rust
impl DmaBuf {
    /// Allocate DMA buffer
    pub fn alloc(size: usize, align: usize) -> Result<Self>;
    
    /// Allocate zeroed DMA buffer
    pub fn alloc_zeroed(size: usize, align: usize) -> Result<Self>;
    
    /// Get slice view
    pub fn as_slice(&self) -> &[u8];
    
    /// Get mutable slice view
    pub fn as_mut_slice(&mut self) -> &mut [u8];
}

impl Drop for DmaBuf {
    fn drop(&mut self) {
        unsafe { spdk_dma_free(self.ptr) };
    }
}
```

## Resource Cleanup

All SPDK resources implement `Drop` for RAII cleanup:

```rust
impl Drop for IoChannel {
    fn drop(&mut self) {
        unsafe { spdk_put_io_channel(self.ptr) };
    }
}

impl Drop for NvmeController {
    fn drop(&mut self) {
        unsafe { spdk_nvme_detach(self.ptr.as_ptr()) };
    }
}

impl Drop for NvmeQpair {
    fn drop(&mut self) {
        unsafe { spdk_nvme_ctrlr_free_io_qpair(self.ptr.as_ptr()) };
    }
}
```

## Send/Sync Considerations

| Type | Send | Sync | Notes |
|------|------|------|-------|
| `SpdkThread` | ❌ | ❌ | Bound to OS thread |
| `CurrentThread` | ❌ | ❌ | Borrowed reference |
| `ThreadHandle` | ✅ | ✅ | Thread-safe messaging |
| `Bdev` | ❌ | ❌ | Conservative default |
| `BdevDesc` | ❌ | ❌ | Must close on opening thread |
| `IoChannel` | ❌ | ❌ | Must stay on creating thread |
| `DmaBuf` | ✅ | ❌ | Can be moved, not shared during I/O |
| `NvmeController` | ✅ | ✅ | Share via Arc; `&mut self` for completions |
| `NvmeQpair` | ❌ | ❌ | Must stay on allocating thread |
| `NvmeNamespace` | ❌ | ❌ | Borrowed from controller |
| `SpdkEvent` | ✅ | ❌ | Can be sent to dispatch on lcore |

## Explicit Handle Model

No thread-local statics needed. Channels are obtained from the device, not the thread:

```rust
// Channel acquisition is per-device, not per-thread:

impl BdevDesc {
    /// Get thread-local I/O channel for this device
    pub fn get_io_channel(&self) -> Result<IoChannel>;
}

```

Await `Blobstore::format` or `Blobstore::load` to obtain an owned mount. They
capture the current SPDK thread ID and fail if there is no current thread.
Native operations check that same ID at runtime; the Rust type does not
encode the reactor lifetime. Call `store.unload().await` on the mounting thread
before stopping it. This consumes the handle and reports teardown errors;
`Drop` starts cleanup without waiting. The owner reactor must keep running for
callbacks to finish; drop is not a shutdown barrier.
The store owns its blob I/O channel; a borrowed `Blob` cannot be used after
close/unload or paired with another store's channel.

### Owned Blobstore transfers

`Blob::read_at(buf, offset)` and `write_at(buf, offset)` transfer a whole
`DmaBuf` or an owned `DmaSlice`. Both the byte offset and transfer length must be multiples of
`store.io_unit_size()`. The future starts on first poll. Awaiting it returns
`BufResult(result, buf)` even on invalid input or a device error. Reuse the
allocation, but do not consume read data unless `result` is `Ok(())`.

For partial transfers, `buf.slice(range)` moves the allocation into an owned
byte range. `slice.into_inner()` recovers the full allocation without copying,
including on rejection or I/O failure. Like slice indexing, invalid bounds
panic. For example, to read one unit into the start of a larger buffer:

```rust
let BufResult(result, slice) = blob.read_at(buf.slice(..unit), offset).await;
let buf = slice.into_inner();
result?;
```

Both methods borrow `&self`, so multiple futures can share a blob on its
owner reactor. Reads may overlap. A write conflicts with any overlapping
transfer on that blob. A future waiting for capacity, pending metadata or
a range conflict keeps its own buffer. Completion wakes eligible waiters
without draining the channel. Conflicting requests respect first-poll order;
independent ranges can proceed. Dropping a queued future removes it without
submitting I/O. After submission the callback owns the buffer until completion,
even if the caller drops the future.

For explicit scheduling, `try_submit_read(buf, offset)` and
`try_submit_write(buf, offset)` use the same byte ranges but submit immediately.
On rejection, `Err((error, buf))` returns the buffer without submitting I/O.
`OperationPending` means a conflict, pending metadata or a full channel.
On acceptance, await the returned `BlobIo` for the same `BufResult` as above.

To switch between blobs with I/O in flight, open them first, then use
`store.cached_blob(id)?` to borrow an already-open handle. A cache miss
returns `None`. Async metadata operations, including `open_blob(id).await`,
drain prior submissions. Open and close callbacks update the handle cache
even if their waiter was dropped. Immediate metadata getters and xattr access
report `OperationPending` while busy. Completions can arrive out of order;
`wait_idle()` drains callbacks but does not report individual I/O errors.

An abandoned write is not a durability acknowledgement. `sync_metadata().await`
persists blob metadata. Await all relevant write results **before** issuing
`BdevDesc::flush().await`: the descriptor does not drain Blobstore I/O. The native
request holds its channel and a reference to the open descriptor, so abandoning
the future neither frees those resources early nor acknowledges durability.

## Error Handling

```rust
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("SPDK error: {0}")]
    Errno(#[from] nix::errno::Errno),
    
    #[error("I/O operation failed")]
    IoError,
    
    #[error("Device not found: {0}")]
    DeviceNotFound(String),
    
    #[error("Channel allocation failed")]
    ChannelAlloc,
    
    #[error("Operation cancelled")]
    Cancelled,
    
    #[error("NVMe error: SCT={sct}, SC={sc}")]
    NvmeError { sct: u8, sc: u8 },
    
    #[error("NVMe controller not found")]
    ControllerNotFound,
    
    #[error("NVMe namespace not found: {0}")]
    NamespaceNotFound(u32),
    
    #[error("NVMe qpair allocation failed")]
    QpairAlloc,
    
    // ... more variants
}

pub type Result<T> = std::result::Result<T, Error>;
```

## Usage Pattern

```rust
use spdk_io::{SpdkEnv, SpdkThread};

fn main() {
    let _env = SpdkEnv::init().unwrap();
    
    // Option 1: Attach to current OS thread
    let thread = SpdkThread::current("main").unwrap();
    run_with_thread(&thread);
    
    // Option 2: Spawn new thread
    let handle = SpdkThread::spawn("worker", |thread| {
        run_with_thread(thread)
    });
    handle.join().unwrap();
}

fn run_with_thread(thread: &SpdkThread) -> Result<()> {
    let ex = smol::LocalExecutor::new();
    futures_lite::future::block_on(ex.run(async {
        ex.spawn(poller_task(thread)).detach();
        
        let bdev = Bdev::get_by_name("Nvme0n1")
            .ok_or(Error::DeviceNotFound("Nvme0n1".into()))?;
        let desc = bdev.open(true)?;
        
        // Get I/O channel FROM THE DESCRIPTOR
        let channel = desc.get_io_channel()?;
        
        let mut buf = DmaBuf::alloc(4096, 4096)?;
        desc.read(&channel, &mut buf, 0, 4096).await?;
        
        Ok(())
    }))
}
```
