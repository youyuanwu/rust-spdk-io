use std::{
    future::Future,
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Waker},
    time::Duration,
};

use futures::FutureExt;
use spdk_io::{Bdev, Blob, Blobstore, BufResult, DmaBuf, Error, Result, SpdkApp};

#[link(
    name = "spdk_bdev_error",
    kind = "static",
    modifiers = "+whole-archive"
)]
unsafe extern "C" {}

const DEVICE: &str = "EE_Malloc0";
const TAG: [u8; 16] = *b"spdk-io.blobtest";

fn rpc_addr() -> String {
    format!("/var/tmp/spdk-io-blob-{}.sock", std::process::id())
}

async fn fail_next_read() -> Result<()> {
    let (done, reply) = spdk_io::completion();
    std::thread::spawn(move || {
        let mut socket = UnixStream::connect(rpc_addr()).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        socket.write_all(br#"{"jsonrpc":"2.0","id":1,"method":"bdev_error_inject_error","params":{"name":"EE_Malloc0","io_type":"read","error_type":"failure","num":1}}"#).unwrap();
        let mut response = String::new();
        BufReader::new(socket).read_line(&mut response).unwrap();
        done.success(response);
    });
    let response = reply.await?;
    assert!(
        response.replace(' ', "").contains("\"result\":true"),
        "{response}"
    );
    Ok(())
}

struct Notified(AtomicBool);

impl std::task::Wake for Notified {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::Relaxed);
    }
}

async fn sliced_transfers(blob: &Blob<'_>, unit: usize) -> Result<()> {
    let mut buf = DmaBuf::alloc_zeroed(3 * unit, unit)?;
    let original = buf.as_ptr();
    buf.as_mut_slice().fill(0x11);
    buf.as_mut_slice()[unit..2 * unit].fill(0x22);
    let Err((Error::InvalidArgument(_), slice)) = blob.try_submit_read(buf.slice(..unit - 1), 0)
    else {
        panic!("unaligned slice length accepted")
    };
    let buf = slice.into_inner();
    let write = blob
        .try_submit_write(buf.slice(unit..2 * unit), unit as u64)
        .unwrap();
    let BufResult(result, slice) = write.await;
    result?;
    let mut buf = slice.into_inner();
    buf.as_mut_slice().fill(0x33);
    let BufResult(result, slice) = blob.read_at(buf.slice(unit..), unit as u64).await;
    result?;
    let buf = slice.into_inner();
    assert_eq!(buf.as_ptr(), original);
    assert!(buf.as_slice()[..unit].iter().all(|&b| b == 0x33));
    assert!(buf.as_slice()[unit..2 * unit].iter().all(|&b| b == 0x22));
    // The adjacent unit written before unload must not have been overwritten.
    assert!(buf.as_slice()[2 * unit..].iter().all(|&b| b == 0x5c));
    Ok(())
}

async fn owned_transfers(blob: &Blob<'_>, unit: usize) -> Result<()> {
    let page = || DmaBuf::alloc_zeroed(unit, unit);
    let offset = (4 * unit) as u64;
    let mut src = page()?;
    src.as_mut_slice().fill(0x35);
    let original = src.as_ptr();
    let BufResult(Err(Error::InvalidArgument(_)), src) = blob.write_at(src, 1).await else {
        panic!("unaligned offset accepted")
    };
    assert_eq!(src.as_ptr(), original);
    let short = DmaBuf::alloc_zeroed(unit - 1, unit)?;
    assert!(matches!(
        blob.read_at(short, 0).await,
        BufResult(Err(Error::InvalidArgument(_)), _)
    ));

    let write = blob.write_at(src, offset);
    let first = blob.try_submit_read(page()?, offset).unwrap();
    let mut write = Box::pin(write);
    let signal = Arc::new(Notified(AtomicBool::new(false)));
    let waker = Waker::from(signal.clone());
    assert!(
        write
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    // A later read must not bypass a queued write, even though the active I/O is a read.
    let buf = page()?;
    let addr = buf.as_ptr();
    let Err((Error::OperationPending, buf)) = blob.try_submit_read(buf, offset) else {
        panic!("later read overtook a waiting write")
    };
    assert_eq!(buf.as_ptr(), addr);
    let unrelated = blob
        .try_submit_write(page()?, offset + unit as u64)
        .unwrap();
    let BufResult(result, _) = first.await;
    result?;
    assert!(signal.0.load(Ordering::Relaxed));
    let BufResult(result, src) = write.await;
    result?;
    assert_eq!(src.as_ptr(), original);
    let BufResult(result, _) = unrelated.await;
    result?;
    let (BufResult(a, buf), BufResult(b, other)) =
        futures::join!(blob.read_at(buf, offset), blob.read_at(page()?, offset));
    a?;
    b?;
    assert!(buf.as_slice().iter().all(|&b| b == 0x35));
    assert_eq!(buf.as_slice(), other.as_slice());

    let active = blob.try_submit_read(other, offset).unwrap();
    let mut cancelled = Box::pin(blob.write_at(page()?, offset));
    assert!(cancelled.as_mut().now_or_never().is_none());
    drop(cancelled);
    let read = blob.try_submit_read(buf, offset).unwrap();
    let BufResult(result, _) = active.await;
    result?;
    let BufResult(result, buf) = read.await;
    result?;
    assert_eq!(buf.as_ptr(), addr);
    assert_eq!(buf.as_slice(), src.as_slice());

    fail_next_read().await?;
    let BufResult(result, buf) = blob.read_at(buf, offset).await;
    assert!(result.is_err());
    assert_eq!(buf.as_ptr(), addr);
    let BufResult(result, buf) = blob.read_at(buf, offset).await;
    result?;
    assert_eq!(buf.as_slice(), src.as_slice());

    // After submission, dropping the future must leave the write and its range active.
    let mut submitted = Box::pin(blob.write_at(src, offset));
    assert!(submitted.as_mut().now_or_never().is_none());
    drop(submitted);
    let Err((Error::OperationPending, buf)) = blob.try_submit_read(buf, offset) else {
        panic!("abandoning a submitted write released its range")
    };
    let BufResult(result, buf) = blob.read_at(buf, offset).await;
    result?;
    let mut src = page()?;
    src.as_mut_slice().fill(0x72);
    let write = blob.try_submit_write(src, offset).unwrap();
    let mut first = Box::pin(blob.read_at(buf, offset));
    let mut second = Box::pin(blob.read_at(page()?, offset));
    let signals = [
        Arc::new(Notified(AtomicBool::new(false))),
        Arc::new(Notified(AtomicBool::new(false))),
    ];
    for (future, signal) in [&mut first, &mut second].into_iter().zip(&signals) {
        let waker = Waker::from(signal.clone());
        assert!(
            future
                .as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
    }
    let BufResult(result, _) = write.await;
    result?;
    // Both waiters must be notified even when neither has been polled again.
    assert!(
        signals
            .iter()
            .all(|signal| signal.0.load(Ordering::Relaxed))
    );
    for read in [first, second] {
        let BufResult(result, buf) = read.await;
        result?;
        assert!(buf.as_slice().iter().all(|&b| b == 0x72));
    }
    Ok(())
}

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
    let page = || DmaBuf::alloc_zeroed(unit, unit);
    let offset = unit as u64;
    let other = store.create_blob().await?;
    assert!(store.cached_blob(other)?.is_none());
    let mut second = store.open_blob(other).await?;
    second.resize(1).await?;
    second.sync_metadata().await?;
    let mut blob = store.open_blob(id).await?;
    blob.resize(1).await?;
    blob.sync_metadata().await?;
    let mut buf = DmaBuf::alloc_zeroed(2 * unit, unit)?;
    buf.as_mut_slice().fill(0xa7);
    let mut completion = blob.try_submit_write(buf, 0).unwrap();
    assert!(
        Pin::new(&mut completion)
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    drop(completion);
    assert!(matches!(
        blob.try_submit_read(page()?, offset),
        Err((Error::OperationPending, _))
    ));
    assert!(matches!(
        blob.try_submit_write(page()?, offset),
        Err((Error::OperationPending, _))
    ));
    let mut next = page()?;
    next.as_mut_slice().fill(0x5c);
    drop(blob.try_submit_write(next, 2 * offset).unwrap());
    assert!(matches!(blob.num_clusters(), Err(Error::OperationPending)));
    let mut second = store.cached_blob(other)?.expect("cached second blob");
    let mut buf = page()?;
    buf.as_mut_slice().fill(0x42);
    drop(second.try_submit_write(buf, 0).unwrap());
    assert!(matches!(
        second.set_xattr(c"busy", b"x"),
        Err(Error::OperationPending)
    ));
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
    let BufResult(result, buf) = store.open_blob(other).await?.read_at(page()?, 0).await;
    result?;
    assert!(buf.as_slice().iter().all(|&b| b == 0x42));
    let mut open = Box::pin(store.open_blob(id));
    assert!(
        open.as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    drop(open);
    assert!(matches!(
        store.cached_blob(other),
        Err(Error::OperationPending)
    ));
    let mut blob = store.open_blob(id).await?;
    assert!(matches!(
        blob.try_submit_read(buf.slice(..0), 0),
        Err((Error::InvalidArgument(_), _))
    ));
    assert!(matches!(
        blob.try_submit_read(page()?, u64::MAX - offset + 1),
        Err((Error::InvalidArgument(_), _))
    ));
    let pair = || DmaBuf::alloc_zeroed(2 * unit, unit);
    let first = blob.try_submit_read(pair()?, 0).unwrap();
    let duplicate = blob.try_submit_read(pair()?, 0).unwrap();
    let last = blob.try_submit_read(page()?, 2 * offset).unwrap();
    assert!(matches!(
        blob.try_submit_write(page()?, offset),
        Err((Error::OperationPending, _))
    ));
    let BufResult(result, buf) = last.await;
    result?;
    assert!(buf.as_slice().iter().all(|&b| b == 0x5c));
    for read in [first, duplicate] {
        let BufResult(result, buf) = read.await;
        result?;
        assert!(buf.as_slice().iter().all(|&b| b == 0xa7));
    }
    drop(blob.try_submit_read(buf, 0).unwrap());
    drop(blob.try_submit_read(page()?, offset).unwrap());
    assert!(blob.wait_idle().now_or_never().is_none());
    blob.wait_idle().await?;
    let mut opts = spdk_io_sys::spdk_bs_opts::default();
    unsafe { spdk_io_sys::spdk_bs_opts_init(&mut opts, size_of::<spdk_io_sys::spdk_bs_opts>()) };
    let mut reads = Vec::new();
    for _ in 0..opts.max_channel_ops {
        reads.push(blob.try_submit_read(page()?, 0).unwrap());
    }
    assert!(matches!(
        blob.try_submit_read(page()?, 0),
        Err((Error::OperationPending, _))
    ));
    let mut queued = Box::pin(blob.read_at(page()?, 0));
    assert!(queued.as_mut().now_or_never().is_none());
    let BufResult(result, buf) = queued.await;
    result?;
    assert!(buf.as_slice().iter().all(|&b| b == 0xa7));
    let pending = blob.try_submit_read(buf, 0).unwrap();
    let concurrent = blob.try_submit_read(page()?, offset).unwrap();
    let mut resize = Box::pin(blob.resize(2));
    assert!(resize.as_mut().now_or_never().is_none());
    resize.await?;
    for read in reads.into_iter().chain([pending, concurrent]) {
        let BufResult(result, buf) = read.now_or_never().expect("resize drained all transfers");
        result?;
        assert!(buf.as_slice().iter().all(|&b| b == 0xa7));
    }
    owned_transfers(&blob, unit).await?;
    sliced_transfers(&blob, unit).await?;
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
        .rpc_addr(&rpc_addr())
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
