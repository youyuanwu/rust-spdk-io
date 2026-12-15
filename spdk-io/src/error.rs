//! Error types for spdk-io

use std::ffi::NulError;

/// Result type for spdk-io operations
pub type Result<T> = std::result::Result<T, Error>;

/// Error type for spdk-io operations
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// SPDK environment initialization failed
    #[error("SPDK environment initialization failed: {0}")]
    EnvInit(String),

    /// SPDK environment already initialized
    #[error("SPDK environment already initialized")]
    AlreadyInitialized,

    /// SPDK environment not initialized
    #[error("SPDK environment not initialized")]
    NotInitialized,

    /// Invalid argument provided
    #[error("Invalid argument: {0}")]
    InvalidArgument(String),

    /// String contains null byte
    #[error("String contains null byte")]
    NulError(#[from] NulError),

    /// I/O operation failed
    #[error("I/O operation failed")]
    IoError,

    /// The backing device does not implement this operation.
    #[error("unsupported operation: {0}")]
    Unsupported(&'static str),

    /// Device not found
    #[error("Device not found: {0}")]
    DeviceNotFound(String),

    /// Channel allocation failed
    #[error("I/O channel allocation failed")]
    ChannelAlloc,

    /// Memory allocation failed
    #[error("Memory allocation failed")]
    MemoryAlloc,

    /// DMA buffer allocation failed
    #[error("DMA buffer allocation failed for {0} bytes")]
    DmaAlloc(usize),

    /// Operation was cancelled
    #[error("Operation cancelled")]
    Cancelled,

    /// An immediate operation would overlap an outstanding request.
    #[error("operation pending; await wait_idle before retrying")]
    OperationPending,

    /// Thread panicked
    #[error("Thread panicked")]
    ThreadPanic,

    /// OS error with errno
    #[error("OS error: {0}")]
    Os(i32),

    /// NVMe command error
    #[error("NVMe error: SCT={sct}, SC={sc}")]
    NvmeError {
        /// Status Code Type
        sct: u8,
        /// Status Code
        sc: u8,
    },

    /// NVMe controller not found
    #[error("NVMe controller not found")]
    ControllerNotFound,

    /// NVMe namespace not found
    #[error("NVMe namespace not found: {0}")]
    NamespaceNotFound(u32),

    /// NVMe qpair allocation failed
    #[error("NVMe qpair allocation failed")]
    QpairAlloc,
}

impl Error {
    /// Create an OS error from errno
    pub fn from_errno(errno: i32) -> Self {
        Error::Os(errno)
    }

    /// Create from SPDK return code (negative errno)
    pub fn from_rc(rc: i32) -> Self {
        if rc < 0 {
            Error::Os(-rc)
        } else {
            Error::Os(rc)
        }
    }
}

impl From<Error> for std::io::Error {
    fn from(error: Error) -> Self {
        use std::io::ErrorKind;
        match error {
            Error::Os(rc) => Self::from_raw_os_error(rc.saturating_abs()),
            Error::InvalidArgument(_) | Error::NulError(_) => {
                Self::new(ErrorKind::InvalidInput, error)
            }
            Error::DeviceNotFound(_) => Self::new(ErrorKind::NotFound, error),
            Error::Unsupported(_) => Self::new(ErrorKind::Unsupported, error),
            Error::OperationPending => Self::new(ErrorKind::WouldBlock, error),
            other => Self::other(other),
        }
    }
}
