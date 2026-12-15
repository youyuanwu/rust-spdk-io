use std::{
    future::Future,
    pin::Pin,
    task::{Context, Waker},
};

use futures::FutureExt;
use spdk_io::{Bdev, Blobstore, DmaBuf, Error, Result, SpdkApp};

#[link(
    name = "spdk_bdev_error",
    kind = "static",
    modifiers = "+whole-archive"
)]
unsafe extern "C" {}

const DEVICE: &str = "EE_Malloc0";
const TAG: [u8; 16] = *b"spdk-io.blobtest";

async fn exercise() -> Result<()> {
    let bdev = Bdev::get_by_name(DEVICE).ok_or_else(|| Error::DeviceNotFound(DEVICE.into()))?;
    assert!(bdev.supports_flush());
    let desc = bdev.open(true)?;
    assert!(matches!(desc.flush().await, Err(Error::IoError)));
    let read_only = bdev.open(false)?;
    assert!(matches!(
        read_only.flush().await,
        Err(Error::Os(libc::EBADF))
    ));

    let temporary = bdev.open(true)?;
    let mut flush = Box::pin(temporary.flush());
    assert!(
        flush
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    drop(flush);
    drop(temporary);
    desc.flush().await?;

    let mut store = Blobstore::format(DEVICE, TAG, &|| {}).await?;
    // Both logical threads are on the single test reactor. Restore its context
    // before checking the result; the event framework reaps the exited thread.
    let wrong_thread_result = unsafe {
        let owner = spdk_io_sys::spdk_get_thread();
        let other =
            spdk_io_sys::spdk_thread_create(c"other-blob-thread".as_ptr(), std::ptr::null());
        if other.is_null() {
            return Err(Error::MemoryAlloc);
        }
        spdk_io_sys::spdk_set_thread(other);
        let result = store.free_clusters();
        spdk_io_sys::spdk_thread_exit(other);
        spdk_io_sys::spdk_set_thread(owner);
        result
    };
    assert!(matches!(
        wrong_thread_result,
        Err(Error::InvalidArgument(_))
    ));
    let id = store.create_blob().await?;
    store.set_super(id).await?;
    let unit = store.io_unit_size() as usize;
    let mut blob = store.open_blob(id).await?;
    blob.resize(1).await?;
    blob.sync_metadata().await?;
    let mut buf = DmaBuf::alloc_zeroed(unit, unit)?;
    buf.as_mut_slice().fill(0xa7);
    let mut completion = blob.write(0, 1, buf)?;
    assert!(
        Pin::new(&mut completion)
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    drop(completion);
    assert!(matches!(blob.num_clusters(), Err(Error::OperationPending)));
    let mut unload = Box::pin(store.unload());
    assert!(
        unload
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    unload.await?;

    let mut store = Blobstore::load(DEVICE, TAG, &|| {}).await?;
    assert_eq!(store.super_blob().await?, id);
    let mut open = Box::pin(store.open_blob(id));
    assert!(
        open.as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    drop(open);
    let mut blob = store.open_blob(id).await?;
    let short = DmaBuf::alloc_zeroed(unit - 1, unit)?;
    assert!(matches!(
        blob.read(0, 1, short),
        Err(Error::InvalidArgument(_))
    ));
    let buf = blob.read(0, 1, DmaBuf::alloc_zeroed(unit, unit)?)?.await?;
    assert!(buf.as_slice().iter().all(|&b| b == 0xa7));
    drop(blob.read(0, 1, buf)?);
    blob.wait_idle().await?;
    blob.set_xattr(c"cancelled-close", b"saved")?;
    let mut close = Box::pin(store.close_blob(id));
    assert!(
        close
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    drop(close);
    assert_eq!(
        store.open_blob(id).await?.xattr(c"cancelled-close")?,
        b"saved"
    );
    store.unload().await
}

#[test]
fn flush_errors_and_abandoned_blob_io() -> Result<()> {
    assert!(matches!(
        Blobstore::format(DEVICE, TAG, &|| {}).now_or_never(),
        Some(Err(Error::NotInitialized))
    ));
    assert!(matches!(
        Blobstore::load(DEVICE, TAG, &|| {}).now_or_never(),
        Some(Err(Error::NotInitialized))
    ));
    let (tx, rx) = std::sync::mpsc::channel();
    SpdkApp::builder()
        .name("blob_test")
        .reactor_mask("0x1")
        .rpc_addr(&format!("/var/tmp/spdk-io-blob-{}.sock", std::process::id()))
        .no_pci(true)
        .no_huge(true)
        .mem_size_mb(512)
        .json_data(r#"{"subsystems":[{"subsystem":"bdev","config":[
            {"method":"bdev_malloc_create","params":{"name":"Malloc0","num_blocks":8192,"block_size":4096}},
            {"method":"bdev_error_create","params":{"base_name":"Malloc0"}},
            {"method":"bdev_error_inject_error","params":{"name":"EE_Malloc0","io_type":"flush","error_type":"failure","num":1}}
        ]}]}"#)
        .run_async(move || async move {
            tx.send(exercise().await).expect("test receiver");
        })?;
    rx.recv().expect("SPDK test callback ran")
}
