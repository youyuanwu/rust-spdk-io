//! Owned, single-reactor Blobstore handles. The caller drives the SPDK reactor.

use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    ffi::{CStr, CString, c_void},
    future::{Future, poll_fn},
    pin::Pin,
    ptr::{self, NonNull},
    rc::Rc,
    task::{Context, Poll, Waker},
};

use futures_channel::oneshot;
use spdk_io_sys::*;

use crate::{CompletionReceiver, CompletionSender, DmaBuf, Error, Result, SpdkThread, completion};

/// An operation result and the original buffer, including on error.
#[must_use]
#[derive(Debug)]
pub struct BufResult<T, B>(pub Result<T>, pub B);

/// A submitted transfer. Dropping this receiver does not cancel native I/O.
#[derive(Debug)]
pub struct BlobIo(oneshot::Receiver<BufResult<(), DmaBuf>>);

impl Future for BlobIo {
    type Output = BufResult<(), DmaBuf>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // Only the native callback owns the sender, and it always returns the buffer.
        Pin::new(&mut self.0)
            .poll(cx)
            .map(|result| result.expect("Blobstore callback dropped without returning its buffer"))
    }
}

fn result<T>(value: T, rc: i32) -> Result<T> {
    if rc == 0 {
        Ok(value)
    } else {
        Err(Error::from_rc(rc))
    }
}

fn status<F: FnOnce(Result<()>) + 'static>(
    submit: impl FnOnce(spdk_blob_op_complete, *mut c_void),
    finish: F,
) {
    unsafe extern "C" fn done<F: FnOnce(Result<()>)>(ctx: *mut c_void, rc: i32) {
        let finish = unsafe { Box::from_raw(ctx.cast::<F>()) };
        finish(result((), rc));
    }
    submit(Some(done::<F>), Box::into_raw(Box::new(finish)).cast());
}

fn value<T, F: FnOnce(Result<T>) + 'static>(
    submit: impl FnOnce(Option<unsafe extern "C" fn(*mut c_void, T, i32)>, *mut c_void),
    finish: F,
) {
    unsafe extern "C" fn done<T, F: FnOnce(Result<T>)>(ctx: *mut c_void, v: T, rc: i32) {
        let finish = unsafe { Box::from_raw(ctx.cast::<F>()) };
        finish(result(v, rc));
    }
    submit(Some(done::<T, F>), Box::into_raw(Box::new(finish)).cast());
}
unsafe extern "C" fn device_event<F: Fn()>(
    _: spdk_bdev_event_type,
    _: *mut spdk_bdev,
    ctx: *mut c_void,
) {
    // mount accepts only static event handlers, including on an unsuccessful unload.
    (unsafe { &*ctx.cast::<F>() })();
}

fn check_owner(id: u64) -> Result<()> {
    let thread = SpdkThread::get_current().ok_or(Error::NotInitialized)?;
    if thread.id() != id {
        return Err(Error::InvalidArgument(
            "not on the Blobstore owner thread".into(),
        ));
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Transfer {
    blob: NonNull<spdk_blob>,
    start: u64,
    end: u64,
    write: bool,
}

impl Transfer {
    fn conflicts(self, other: Self) -> bool {
        self.blob == other.blob
            && (self.write || other.write)
            && self.start < other.end
            && other.start < self.end
    }
}

struct Mounted {
    bs: NonNull<spdk_blob_store>,
    channel: NonNull<spdk_io_channel>,
    owner_id: u64,
    open: RefCell<BTreeMap<u64, NonNull<spdk_blob>>>,
    metadata_pending: Cell<bool>,
    transfers: RefCell<Vec<Transfer>>,
    max_transfers: usize,
    waiting: RefCell<Vec<Rc<Waiter>>>,
    idle_waiter: Cell<Option<Waker>>,
    unloaded: Cell<Option<CompletionSender<()>>>,
}

struct Waiter {
    transfer: Transfer,
    waker: Cell<Option<Waker>>,
}

struct Queued<'a> {
    mount: &'a Mounted,
    waiter: Rc<Waiter>,
}

impl Drop for Queued<'_> {
    fn drop(&mut self) {
        self.mount
            .waiting
            .borrow_mut()
            .retain(|w| !Rc::ptr_eq(w, &self.waiter));
        self.mount.wake_ready();
    }
}

impl Mounted {
    fn busy(&self) -> bool {
        self.metadata_pending.get() || !self.transfers.borrow().is_empty()
    }

    fn can_submit(&self, transfer: Transfer, earlier: &[Rc<Waiter>]) -> bool {
        let active = self.transfers.borrow();
        !self.metadata_pending.get()
            && active.len() < self.max_transfers
            && !active.iter().any(|p| p.conflicts(transfer))
            && !earlier.iter().any(|w| w.transfer.conflicts(transfer))
    }

    fn wake_ready(&self) {
        // Never invoke executor code with the queue borrowed. A wake is not a
        // reservation: the next poll rechecks capacity and earlier conflicts.
        let wakers: Vec<_> = {
            let waiting = self.waiting.borrow();
            waiting
                .iter()
                .enumerate()
                .filter(|(i, w)| self.can_submit(w.transfer, &waiting[..*i]))
                .filter_map(|(_, w)| w.waker.take())
                .take(self.max_transfers - self.transfers.borrow().len())
                .collect()
        };
        for waker in wakers {
            waker.wake();
        }
    }

    fn completed(&self) {
        self.wake_ready();
        if !self.busy()
            && let Some(waker) = self.idle_waiter.take()
        {
            waker.wake();
        }
    }
}

/// A mounted store with one owner thread and one private Blobstore I/O channel.
/// Async metadata methods drain prior work. Synchronous metadata access
/// returns [`Error::OperationPending`] while the mount is busy. Independent
/// transfers may overlap up to the native channel's operation limit.
/// Await `unload` on that thread before stopping it. Dropping a mount initiates
/// cleanup but does not wait for outstanding callbacks.
pub struct Blobstore {
    mount: Rc<Mounted>,
    unit: u64,
    cluster: u64,
}

impl Blobstore {
    /// Destructively format a new device on the current SPDK thread. The caller must exclusively own its
    /// storage; never use this as a fallback for `load`.
    pub async fn format<F: Fn() + Sync>(
        name: &str,
        tag: [u8; 16],
        event: &'static F,
    ) -> Result<Self> {
        Self::mount(name, tag, event, true).await
    }

    /// Load an existing store of the expected type on the current SPDK thread, without formatting it.
    /// The event handler runs on a bdev event and must not unwind.
    ///
    /// ```no_run
    /// use spdk_io::{Blobstore, BufResult, DmaBuf, Result};
    ///
    /// # async fn read_super(name: &str, tag: [u8; 16]) -> Result<DmaBuf> {
    /// // Call on the owner reactor, with exclusive access to the device.
    /// let mut store = Blobstore::load(name, tag, &|| std::process::abort()).await?;
    /// let unit = store.io_unit_size() as usize;
    /// let id = store.super_blob().await?;
    /// let buf = DmaBuf::alloc_zeroed(unit, unit)?;
    /// let BufResult(result, buf) = store.open_blob(id).await?.read_at(buf, 0).await;
    /// result?;
    /// store.unload().await?;
    /// Ok(buf)
    /// # }
    /// ```
    pub async fn load<F: Fn() + Sync>(
        name: &str,
        tag: [u8; 16],
        event: &'static F,
    ) -> Result<Self> {
        Self::mount(name, tag, event, false).await
    }

    async fn mount<F: Fn() + Sync>(
        name: &str,
        tag: [u8; 16],
        event: &'static F,
        format: bool,
    ) -> Result<Self> {
        let owner_id = SpdkThread::get_current().ok_or(Error::NotInitialized)?.id();
        let name = CString::new(name)?;
        let mut dev = ptr::null_mut();
        let rc = unsafe {
            spdk_bdev_create_bs_dev_ext(
                name.as_ptr(),
                Some(device_event::<F>),
                ptr::from_ref(event).cast_mut().cast(),
                &mut dev,
            )
        };
        if rc != 0 {
            return Err(Error::from_rc(rc));
        }
        let mut opts = spdk_bs_opts::default();
        unsafe { spdk_bs_opts_init(&mut opts, size_of::<spdk_bs_opts>()) };
        let max_transfers = opts.max_channel_ops as usize;
        opts.bstype.bstype = tag.map(|b| b as _);
        let mount = if format { spdk_bs_init } else { spdk_bs_load };
        let (tx, rx) = completion();
        value(
            |cb, ctx| unsafe { mount(dev, &mut opts, cb, ctx) },
            move |raw| {
                let bs = match raw.and_then(|p| NonNull::new(p).ok_or(Error::IoError)) {
                    Ok(bs) => bs,
                    Err(e) => return tx.error(e),
                };
                let Some(channel) = NonNull::new(unsafe { spdk_bs_alloc_io_channel(bs.as_ptr()) })
                else {
                    status(
                        |cb, ctx| unsafe { spdk_bs_unload(bs.as_ptr(), cb, ctx) },
                        move |r| tx.error(r.err().unwrap_or(Error::ChannelAlloc)),
                    );
                    return;
                };
                tx.success(Self {
                    mount: Rc::new(Mounted {
                        bs,
                        channel,
                        owner_id,
                        open: RefCell::default(),
                        metadata_pending: Cell::new(false),
                        transfers: RefCell::default(),
                        max_transfers,
                        waiting: RefCell::default(),
                        idle_waiter: Cell::default(),
                        unloaded: Cell::default(),
                    }),
                    unit: unsafe { spdk_bs_get_io_unit_size(bs.as_ptr()) },
                    cluster: unsafe { spdk_bs_get_cluster_size(bs.as_ptr()) },
                });
            },
        );
        rx.await
    }

    /// Wait for all native callbacks, including those with abandoned receivers.
    pub async fn wait_idle(&mut self) -> Result<()> {
        poll_fn(|cx| {
            check_owner(self.mount.owner_id)?;
            if self.mount.busy() {
                self.mount.idle_waiter.set(Some(cx.waker().clone()));
                Poll::Pending
            } else {
                Poll::Ready(Ok(()))
            }
        })
        .await
    }

    fn ready(&self) -> Result<()> {
        check_owner(self.mount.owner_id)?;
        if self.mount.busy() {
            return Err(Error::OperationPending);
        }
        Ok(())
    }

    fn request<T, U>(
        &self,
        apply: impl FnOnce(&Mounted, T) -> Result<U> + 'static,
    ) -> (impl FnOnce(Result<T>) + 'static, CompletionReceiver<U>)
    where
        U: 'static,
    {
        let (tx, rx) = completion();
        let mount = self.mount.clone();
        mount.metadata_pending.set(true);
        (
            move |r: Result<T>| {
                let r = r.and_then(|v| apply(&mount, v));
                mount.metadata_pending.set(false);
                mount.completed();
                tx.complete(r);
            },
            rx,
        )
    }

    pub fn io_unit_size(&self) -> u64 {
        self.unit
    }
    pub fn cluster_size(&self) -> u64 {
        self.cluster
    }
    pub fn free_clusters(&self) -> Result<u64> {
        self.ready()?;
        Ok(unsafe { spdk_bs_free_cluster_count(self.mount.bs.as_ptr()) })
    }
    pub async fn create_blob(&mut self) -> Result<u64> {
        self.wait_idle().await?;
        let (done, rx) = self.request(|_, id| Ok(id));
        value(
            |cb, ctx| unsafe { spdk_bs_create_blob(self.mount.bs.as_ptr(), cb, ctx) },
            done,
        );
        rx.await
    }
    pub async fn set_super(&mut self, blob: u64) -> Result<()> {
        self.wait_idle().await?;
        let (done, rx) = self.request(|_, ()| Ok(()));
        status(
            |cb, ctx| unsafe { spdk_bs_set_super(self.mount.bs.as_ptr(), blob, cb, ctx) },
            done,
        );
        rx.await
    }
    pub async fn super_blob(&mut self) -> Result<u64> {
        self.wait_idle().await?;
        let (done, rx) = self.request(|_, id| Ok(id));
        value(
            |cb, ctx| unsafe { spdk_bs_get_super(self.mount.bs.as_ptr(), cb, ctx) },
            done,
        );
        rx.await
    }
    pub async fn open_blob(&mut self, id: u64) -> Result<Blob<'_>> {
        self.wait_idle().await?;
        let cached = self.mount.open.borrow().get(&id).copied();
        let ptr = if let Some(ptr) = cached {
            ptr
        } else {
            let (done, rx) = self.request(move |m, raw| {
                let ptr = NonNull::new(raw).ok_or(Error::IoError)?;
                m.open.borrow_mut().insert(id, ptr);
                Ok(ptr)
            });
            value(
                |cb, ctx| unsafe { spdk_bs_open_blob(self.mount.bs.as_ptr(), id, cb, ctx) },
                done,
            );
            rx.await?
        };
        Ok(Blob { store: self, ptr })
    }

    /// Borrow an already-open blob without draining data transfers. Returns
    /// `None` on a cache miss; use [`Self::open_blob`] to open it after a drain.
    pub fn cached_blob(&mut self, id: u64) -> Result<Option<Blob<'_>>> {
        check_owner(self.mount.owner_id)?;
        if self.mount.metadata_pending.get() {
            return Err(Error::OperationPending);
        }
        let cached = self.mount.open.borrow().get(&id).copied();
        Ok(cached.map(|ptr| Blob { store: self, ptr }))
    }

    pub async fn close_blob(&mut self, id: u64) -> Result<()> {
        self.wait_idle().await?;
        let cached = self.mount.open.borrow().get(&id).copied();
        if let Some(blob) = cached {
            let (done, rx) = self.request(move |m, ()| {
                m.open.borrow_mut().remove(&id);
                Ok(())
            });
            status(
                |cb, ctx| unsafe { spdk_blob_close(blob.as_ptr(), cb, ctx) },
                done,
            );
            rx.await?;
        }
        Ok(())
    }
    /// Drain submitted transfers, close cached handles, and unload on the owner
    /// reactor. Prefer this over `Drop` when teardown errors must be returned.
    pub async fn unload(self) -> Result<()> {
        check_owner(self.mount.owner_id)?;
        let (tx, rx) = completion();
        self.mount.unloaded.set(Some(tx));
        drop(self);
        rx.await
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        let close = Box::new(Teardown {
            bs: self.bs,
            open: std::mem::take(self.open.get_mut()).into_values(),
            done: self.unloaded.take(),
        });
        if let Err(e) = check_owner(self.owner_id) {
            close.finish(Err(e));
            return;
        }
        unsafe { spdk_bs_free_io_channel(self.channel.as_ptr()) };
        close.next();
    }
}

struct Teardown {
    bs: NonNull<spdk_blob_store>,
    open: std::collections::btree_map::IntoValues<u64, NonNull<spdk_blob>>,
    done: Option<CompletionSender<()>>,
}

impl Teardown {
    fn finish(self, r: Result<()>) {
        if let Err(e) = &r {
            eprintln!("failed to unload Blobstore: {e}");
        }
        if let Some(tx) = self.done {
            tx.complete(r);
        }
    }

    fn next(mut self: Box<Self>) {
        if let Some(blob) = self.open.next() {
            unsafe {
                spdk_blob_close(
                    blob.as_ptr(),
                    Some(Self::closed),
                    Box::into_raw(self).cast(),
                );
            }
        } else {
            let bs = self.bs;
            status(
                |cb, ctx| unsafe { spdk_bs_unload(bs.as_ptr(), cb, ctx) },
                move |r| self.finish(r),
            );
        }
    }

    unsafe extern "C" fn closed(ctx: *mut c_void, rc: i32) {
        let rc = if rc == 0 {
            // Close can complete inline. Queue the next step rather than recurse
            // once per cached blob on the reactor stack.
            unsafe { spdk_thread_send_msg(spdk_get_thread(), Some(Self::resume), ctx) }
        } else {
            rc
        };
        if rc != 0 {
            unsafe { Box::from_raw(ctx.cast::<Self>()) }.finish(Err(Error::from_rc(rc)));
        }
    }

    unsafe extern "C" fn resume(ctx: *mut c_void) {
        unsafe { Box::from_raw(ctx.cast::<Self>()) }.next();
    }
}

/// Exclusive borrowed view of a blob in a mounted store.
pub struct Blob<'a> {
    store: &'a mut Blobstore,
    ptr: NonNull<spdk_blob>,
}

impl Blob<'_> {
    /// Wait before another immediate operation if a prior request was abandoned.
    pub async fn wait_idle(&mut self) -> Result<()> {
        self.store.wait_idle().await
    }

    pub fn num_clusters(&self) -> Result<u64> {
        self.store.ready()?;
        Ok(unsafe { spdk_blob_get_num_clusters(self.ptr.as_ptr()) })
    }
    pub async fn resize(&mut self, clusters: u64) -> Result<()> {
        self.store.wait_idle().await?;
        let (done, rx) = self.store.request(|_, ()| Ok(()));
        status(
            |cb, ctx| unsafe { spdk_blob_resize(self.ptr.as_ptr(), clusters, cb, ctx) },
            done,
        );
        rx.await
    }
    /// Synchronize blob metadata, not the underlying device's volatile data cache.
    pub async fn sync_metadata(&mut self) -> Result<()> {
        self.store.wait_idle().await?;
        let (done, rx) = self.store.request(|_, ()| Ok(()));
        status(
            |cb, ctx| unsafe { spdk_blob_sync_md(self.ptr.as_ptr(), cb, ctx) },
            done,
        );
        rx.await
    }
    pub fn xattr(&self, name: &CStr) -> Result<Vec<u8>> {
        self.store.ready()?;
        let mut data = ptr::null();
        let mut len = 0;
        let rc = unsafe {
            spdk_blob_get_xattr_value(self.ptr.as_ptr(), name.as_ptr(), &mut data, &mut len)
        };
        if rc != 0 {
            return Err(Error::from_rc(rc));
        }
        if len == 0 {
            return Ok(Vec::new());
        }
        if data.is_null() || len > isize::MAX as usize {
            return Err(Error::IoError);
        }
        Ok(unsafe { std::slice::from_raw_parts(data.cast::<u8>(), len) }.to_vec())
    }
    pub fn set_xattr(&mut self, name: &CStr, value: &[u8]) -> Result<()> {
        self.store.ready()?;
        let len = u16::try_from(value.len())
            .map_err(|_| Error::InvalidArgument("xattr too long".into()))?;
        let rc = unsafe {
            spdk_blob_set_xattr(self.ptr.as_ptr(), name.as_ptr(), value.as_ptr().cast(), len)
        };
        if rc != 0 {
            Err(Error::from_rc(rc))
        } else {
            Ok(())
        }
    }

    /// Read the entire buffer at a byte offset. Both offset and length must
    /// be multiples of the I/O unit. Wait asynchronously for admission and
    /// return the original allocation even on error. Only use the data on success.
    pub async fn read_at(&self, buf: DmaBuf, offset: u64) -> BufResult<(), DmaBuf> {
        self.transfer_at(false, buf, offset).await
    }

    /// Write the entire buffer at a byte offset, waiting as in [`Self::read_at`].
    /// Successful completion does not flush the device.
    pub async fn write_at(&self, buf: DmaBuf, offset: u64) -> BufResult<(), DmaBuf> {
        self.transfer_at(true, buf, offset).await
    }

    /// Submit a byte-offset read immediately. Rejection returns `(error, buffer)`
    /// without submitting I/O. On acceptance await the returned [`BlobIo`].
    pub fn try_submit_read(
        &self,
        buf: DmaBuf,
        offset: u64,
    ) -> std::result::Result<BlobIo, (Error, DmaBuf)> {
        self.try_submit(false, buf, offset)
    }

    /// Immediate write counterpart of [`Self::try_submit_read`].
    pub fn try_submit_write(
        &self,
        buf: DmaBuf,
        offset: u64,
    ) -> std::result::Result<BlobIo, (Error, DmaBuf)> {
        self.try_submit(true, buf, offset)
    }

    fn byte_range(&self, write: bool, buf: &DmaBuf, offset: u64) -> Result<Transfer> {
        let unit = self.store.unit;
        let len = buf.len() as u64;
        if unit == 0 || !offset.is_multiple_of(unit) || !len.is_multiple_of(unit) {
            return Err(Error::InvalidArgument(
                "unaligned blob offset or length".into(),
            ));
        }
        let end = offset
            .checked_add(len)
            .ok_or_else(|| Error::InvalidArgument("blob byte range overflow".into()))?;
        Ok(Transfer {
            blob: self.ptr,
            start: offset / unit,
            end: end / unit,
            write,
        })
    }

    fn check_transfer(&self, transfer: Transfer, queued: Option<&Queued<'_>>) -> Result<()> {
        let mount = &self.store.mount;
        check_owner(mount.owner_id)?;
        if mount.metadata_pending.get() {
            return Err(Error::OperationPending);
        }
        // Resizes cannot run until every transfer completes.
        let capacity = unsafe { spdk_blob_get_num_io_units(self.ptr.as_ptr()) };
        if transfer.start >= transfer.end || transfer.end > capacity {
            return Err(Error::InvalidArgument(
                "transfer exceeds blob capacity".into(),
            ));
        }
        let waiting = mount.waiting.borrow();
        let earlier = queued.map_or(waiting.len(), |q| {
            waiting
                .iter()
                .position(|w| Rc::ptr_eq(w, &q.waiter))
                .expect("registered waiter")
        });
        if !mount.can_submit(transfer, &waiting[..earlier]) {
            return Err(Error::OperationPending);
        }
        Ok(())
    }

    fn try_submit(
        &self,
        write: bool,
        buf: DmaBuf,
        offset: u64,
    ) -> std::result::Result<BlobIo, (Error, DmaBuf)> {
        let transfer = match self.byte_range(write, &buf, offset) {
            Ok(t) => t,
            Err(e) => return Err((e, buf)),
        };
        if let Err(e) = self.check_transfer(transfer, None) {
            return Err((e, buf));
        }
        Ok(self.submit_owned(transfer, buf))
    }

    async fn transfer_at(&self, write: bool, buf: DmaBuf, offset: u64) -> BufResult<(), DmaBuf> {
        let transfer = match self.byte_range(write, &buf, offset) {
            Ok(t) => t,
            Err(e) => return BufResult(Err(e), buf),
        };
        let mount = &self.store.mount;
        let mut queued: Option<Queued<'_>> = None;
        let admission = poll_fn(|cx| {
            match self.check_transfer(transfer, queued.as_ref()) {
                Err(Error::OperationPending) => {}
                outcome => return Poll::Ready(outcome),
            }
            let q = queued.get_or_insert_with(|| {
                let waiter = Rc::new(Waiter {
                    transfer,
                    waker: Cell::default(),
                });
                mount.waiting.borrow_mut().push(waiter.clone());
                Queued { mount, waiter }
            });
            q.waiter.waker.set(Some(cx.waker().clone()));
            Poll::Pending
        })
        .await;
        if let Err(e) = admission {
            return BufResult(Err(e), buf);
        }
        let io = self.submit_owned(transfer, buf);
        drop(queued);
        io.await
    }

    fn submit_owned(&self, transfer: Transfer, buf: DmaBuf) -> BlobIo {
        let (tx, rx) = oneshot::channel();
        self.submit(transfer, buf, move |r, buf| {
            // A dropped future abandons the result, not the submitted DMA.
            let _ = tx.send(BufResult(r, buf));
        });
        BlobIo(rx)
    }

    /// Submit a read measured in Blobstore I/O units. The completion owns and
    /// returns the buffer; dropping the waiter does not cancel native I/O.
    /// Concurrent reads may overlap. Returns [`Error::OperationPending`] for an
    /// overlapping write, pending metadata, or a full channel submission budget.
    pub fn read(
        &mut self,
        offset: u64,
        units: u64,
        buf: DmaBuf,
    ) -> Result<CompletionReceiver<DmaBuf>> {
        self.transfer(false, offset, units, buf)
    }
    /// Like `read`, but writes from the supplied DMA buffer. Any pending
    /// transfer overlapping this range on this blob prevents submission.
    pub fn write(
        &mut self,
        offset: u64,
        units: u64,
        buf: DmaBuf,
    ) -> Result<CompletionReceiver<DmaBuf>> {
        self.transfer(true, offset, units, buf)
    }
    fn transfer(
        &mut self,
        write: bool,
        offset: u64,
        units: u64,
        buf: DmaBuf,
    ) -> Result<CompletionReceiver<DmaBuf>> {
        let unit = self.store.unit;
        if unit == 0
            || units.checked_mul(unit).is_none_or(|n| n > buf.len() as u64)
            || offset.checked_add(units).is_none()
        {
            return Err(Error::InvalidArgument(
                "transfer exceeds buffer or blob capacity".into(),
            ));
        }
        let transfer = Transfer {
            blob: self.ptr,
            start: offset,
            end: offset + units,
            write,
        };
        self.check_transfer(transfer, None)?;
        let (tx, rx) = completion();
        self.submit(transfer, buf, move |r, buf| tx.complete(r.map(|()| buf)));
        Ok(rx)
    }

    fn submit(
        &self,
        transfer: Transfer,
        mut buf: DmaBuf,
        complete: impl FnOnce(Result<()>, DmaBuf) + 'static,
    ) {
        let mount = self.store.mount.clone();
        mount.transfers.borrow_mut().push(transfer);
        let data = buf.as_mut_ptr().cast();
        let done = move |r: Result<()>| {
            {
                let mut pending = mount.transfers.borrow_mut();
                // Identical outstanding reads are interchangeable; remove just one.
                let index = pending
                    .iter()
                    .position(|p| *p == transfer)
                    .expect("submitted transfer");
                pending.swap_remove(index);
            }
            mount.completed();
            complete(r, buf);
        };
        let op = if transfer.write {
            spdk_blob_io_write
        } else {
            spdk_blob_io_read
        };
        status(
            |cb, ctx| unsafe {
                op(
                    self.ptr.as_ptr(),
                    self.store.mount.channel.as_ptr(),
                    data,
                    transfer.start,
                    transfer.end - transfer.start,
                    cb,
                    ctx,
                )
            },
            done,
        );
    }
}
