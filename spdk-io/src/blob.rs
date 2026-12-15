//! Owned, single-reactor Blobstore handles. The caller drives the SPDK reactor.

use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    ffi::{CStr, CString, c_void},
    future::poll_fn,
    ptr::{self, NonNull},
    rc::Rc,
    task::{Poll, Waker},
};

use spdk_io_sys::*;

use crate::{CompletionReceiver, CompletionSender, DmaBuf, Error, Result, SpdkThread, completion};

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

struct Mounted {
    bs: NonNull<spdk_blob_store>,
    channel: NonNull<spdk_io_channel>,
    owner_id: u64,
    open: RefCell<BTreeMap<u64, NonNull<spdk_blob>>>,
    pending: Cell<bool>,
    waiter: Cell<Option<Waker>>,
    unloaded: Cell<Option<CompletionSender<()>>>,
}

/// A mounted store with one owner thread and one private Blobstore I/O channel.
/// Async metadata methods wait for prior work. Immediate getters, xattr access
/// and data submissions return [`Error::OperationPending`] if the mount is busy.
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
    /// use spdk_io::{Blobstore, DmaBuf, Result};
    ///
    /// # async fn read_super(name: &str, tag: [u8; 16]) -> Result<DmaBuf> {
    /// // Call on the owner reactor, with exclusive access to the device.
    /// let mut store = Blobstore::load(name, tag, &|| std::process::abort()).await?;
    /// let unit = store.io_unit_size() as usize;
    /// let id = store.super_blob().await?;
    /// let buf = DmaBuf::alloc_zeroed(unit, unit)?;
    /// let buf = store.open_blob(id).await?.read(0, 1, buf)?.await?;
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
                        pending: Cell::new(false),
                        waiter: Cell::default(),
                        unloaded: Cell::default(),
                    }),
                    unit: unsafe { spdk_bs_get_io_unit_size(bs.as_ptr()) },
                    cluster: unsafe { spdk_bs_get_cluster_size(bs.as_ptr()) },
                });
            },
        );
        rx.await
    }

    /// Wait for any previously submitted operation, including an abandoned one.
    pub async fn wait_idle(&mut self) -> Result<()> {
        poll_fn(|cx| {
            check_owner(self.mount.owner_id)?;
            if self.mount.pending.get() {
                self.mount.waiter.set(Some(cx.waker().clone()));
                Poll::Pending
            } else {
                Poll::Ready(Ok(()))
            }
        })
        .await
    }

    fn ready(&self) -> Result<()> {
        check_owner(self.mount.owner_id)?;
        if self.mount.pending.get() {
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
        mount.pending.set(true);
        (
            move |r: Result<T>| {
                let r = r.and_then(|v| apply(&mount, v));
                mount.pending.set(false);
                if let Some(waker) = mount.waiter.take() {
                    waker.wake();
                }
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

    /// Submit a read measured in Blobstore I/O units. The completion owns and
    /// returns the buffer; dropping the waiter does not cancel native I/O.
    pub fn read(
        &mut self,
        offset: u64,
        units: u64,
        buf: DmaBuf,
    ) -> Result<CompletionReceiver<DmaBuf>> {
        self.transfer(false, offset, units, buf)
    }
    /// Like `read`, but writes from the supplied DMA buffer.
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
        mut buf: DmaBuf,
    ) -> Result<CompletionReceiver<DmaBuf>> {
        let clusters = self.num_clusters()?;
        let unit = self.store.unit;
        if units == 0
            || unit == 0
            || units.checked_mul(unit).is_none_or(|n| n > buf.len() as u64)
            || offset
                .checked_add(units)
                .and_then(|n| n.checked_mul(unit))
                .zip(clusters.checked_mul(self.store.cluster))
                .is_none_or(|(end, capacity)| end > capacity)
        {
            return Err(Error::InvalidArgument(
                "transfer exceeds buffer or blob capacity".into(),
            ));
        }
        let data = buf.as_mut_ptr().cast();
        let (done, rx) = self.store.request(move |_, ()| Ok(buf));
        let op = if write {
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
                    offset,
                    units,
                    cb,
                    ctx,
                )
            },
            done,
        );
        Ok(rx)
    }
}
