# spdk-io

High-level async Rust bindings for [SPDK](https://spdk.io/) (Storage Performance Development Kit).

## Overview

**spdk-io** enables Rust applications to leverage SPDK's high-performance user-space storage stack with native async/await syntax. It provides:

- **Async/await I/O** - No manual callback management
- **Runtime-agnostic** - Works with Tokio, smol, async-executor, or any local executor
- **Block device API** - `Bdev`, `BdevDesc` for bdev read/write and explicit whole-device flush
- **Blobstore API** - format/load on the current SPDK thread, explicit unload, blob lifecycle and metadata, and [concurrent I/O using owned DMA buffers](docs/design/memory.md#owned-blobstore-transfers)
- **Direct NVMe API** - `NvmeController`, `NvmeQpair` for low-level NVMe access
- **Multi-core I/O** - `SpdkEvent` for dispatching work across reactor cores
- **Safe wrappers** - RAII resource management, Rust safety over raw FFI

## Workspace Structure

```
spdk-io/
├── spdk-io/           # High-level async Rust API
├── spdk-io-sys/       # Low-level FFI bindings (bindgen)
├── pkgconf/           # Build helper for pkg-config parsing
└── docs/design/       # Design documentation
```

## Prerequisites

The SDK build pins SPDK v26.09 with bundled DPDK 26.03.0. SPDK must be
accessible via `pkg-config`; the Rust library links against it statically.

### Install SPDK (Ubuntu/Debian)

```bash
# Option 1: Use the CI package on Ubuntu 26.04 amd64
sudo apt install ./spdk_26.09_amd64.deb

# Option 2: Build the pinned SDK from this repository
sudo apt install dpkg-dev
cmake -S . -B build
sudo cmake --build build --target spdk_pkgdep
cmake --build build --target configure_spdk
cmake --build build --target spdk_deb --parallel 2
sudo cmake --build build --target spdk_install
```

The Debian package stages SPDK's native SDK and its bundled dependencies
under `/opt/spdk`; it does not install SPDK's Python package. The build
uses `dpkg-shlibdeps` to match the native libraries on the build host.
Build locally for other releases: Ubuntu 26.04 uses `libfuse3-4`, not
the `libfuse3-3` ABI used by Ubuntu 24.04. CI installs and tests the
package in an [Ubuntu 26.04 QEMU guest](tests/infra/Infra.md).

Ensure `PKG_CONFIG_PATH` includes SPDK:
```bash
export PKG_CONFIG_PATH=/opt/spdk/lib/pkgconfig:$PKG_CONFIG_PATH
```

## Building

The CMake SDK includes the OCF caching bdev by default. Applications must
still link the module and create an OCF bdev to use caching. For an SDK
without OCF, configure with `cmake -S . -B build-no-ocf -DSPDK_WITH_OCF=OFF`
and build the `configure_spdk` and `spdk_deb` targets in that directory.
Existing build directories retain their cached setting; use `-DSPDK_WITH_OCF=ON`
to enable it there.

SPDK v26.09 takes NVMe-oF subsystem serial and model numbers at creation.
Pass them in `NvmfSubsystemOpts` to `create_subsystem`; the post-creation
`set_serial_number` and `set_model_number` methods are no longer available.

```bash
cargo build
```

## Blobstore I/O

Use byte offsets with `read_at` and `write_at`. Each future waits for a
channel slot and conflicting ranges, then returns the original buffer
alongside the result. For example, with an open blob and two allocated units:

```rust
use spdk_io::{Blob, BufResult, DmaBuf, Result};

async fn read_pair(blob: &Blob<'_>, unit: usize) -> Result<(DmaBuf, DmaBuf)> {
    let first = DmaBuf::alloc_zeroed(unit, unit)?;
    let second = DmaBuf::alloc_zeroed(unit, unit)?;
    let (BufResult(a, first), BufResult(b, second)) = futures::join!(
        blob.read_at(first, 0),
        blob.read_at(second, unit as u64),
    );
    a?;
    b?;
    Ok((first, second))
}
```

For immediate admission or rejection, use `try_submit_read` or
`try_submit_write`. All four methods accept an entire `DmaBuf` or an owned
`buf.slice(..len)`. Recover the full buffer with `slice.into_inner()` after
completion. Neither API requires a new runtime.

## Testing

Tests can run without hugepages using `no_huge` mode:

```bash
# Run all tests (requires root or appropriate capabilities)
sudo -E cargo test

# Run specific test
sudo -E cargo test --package spdk-io --test app_test
```

For NVMf tests, start the target first:
```bash
# Terminal 1: Start NVMf target
sudo /opt/spdk/bin/nvmf_tgt -m 0x4

# Terminal 2: Run tests
sudo -E cargo test --package spdk-io --test nvmf_test
```

## Quick Example

`SpdkApp` does not install OS signal handlers. Long-running applications
should register their own before startup and use them to notify the work loop.
After draining, call `SpdkApp::stop()` with `run`, or simply return from the
`run_async` future as below.

```rust
use spdk_io::{SpdkApp, Bdev, DmaBuf};

fn main() {
    SpdkApp::builder()
        .name("example")
        .json_data(r#"{
            "subsystems": [{
                "subsystem": "bdev",
                "config": [{
                    "method": "bdev_null_create",
                    "params": {"name": "Null0", "num_blocks": 1024, "block_size": 512}
                }]
            }]
        }"#)
        .run_async(|| async {
            let bdev = Bdev::get_by_name("Null0").unwrap();
            let desc = bdev.open(true).unwrap();
            let channel = desc.get_io_channel().unwrap();

            let mut buf = DmaBuf::alloc(512, 512).unwrap();
            buf.as_mut_slice().fill(0xAB);

            desc.write(&channel, &buf, 0, 512).await.unwrap();
            desc.read(&channel, &mut buf, 0, 512).await.unwrap();

        })
        .unwrap();
}
```

## Documentation

See [docs/design/](docs/design/README.md) for detailed design documentation:

- [Implementation Status](docs/design/status.md)
- [Core Types](docs/design/core-types.md) - SpdkApp, SpdkThread, SpdkEvent
- [NVMe API](docs/design/nvme.md) - Direct NVMe driver access
- [Memory & Thread Safety](docs/design/memory.md) - Send/Sync considerations

## License

MIT
