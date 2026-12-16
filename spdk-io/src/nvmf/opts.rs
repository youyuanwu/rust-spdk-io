//! NVMf target and transport options.

use crate::{Error, Result};
use spdk_io_sys::{
    spdk_nvmf_subsystem_opts, spdk_nvmf_subsystem_opts_init,
    spdk_nvmf_subtype_SPDK_NVMF_SUBTYPE_NVME,
};

/// NVMf target options.
#[derive(Debug, Default, Clone)]
pub struct NvmfTargetOpts {
    /// Target name
    pub name: Option<String>,
    /// Max subsystems
    pub max_subsystems: Option<u32>,
}

/// NVMf transport options.
#[derive(Debug, Default, Clone)]
pub struct NvmfTransportOpts {
    /// Max I/O size in bytes
    pub max_io_size: Option<u32>,
    /// I/O unit size in bytes
    pub io_unit_size: Option<u32>,
    /// Max queue pairs per controller
    pub max_qpairs_per_ctrlr: Option<u16>,
    /// In-capsule data size
    pub in_capsule_data_size: Option<u32>,
    /// Max AQ depth
    pub max_aq_depth: Option<u32>,
}

/// NVMf subsystem options.
#[derive(Debug, Default, Clone)]
pub struct NvmfSubsystemOpts {
    /// Serial number at creation (up to 20 printable ASCII bytes).
    pub serial_number: Option<String>,
    /// Model number at creation (up to 40 printable ASCII bytes).
    pub model_number: Option<String>,
    /// Allow any host to connect
    pub allow_any_host: bool,
}

impl NvmfSubsystemOpts {
    pub(crate) fn to_native(&self) -> Result<spdk_nvmf_subsystem_opts> {
        let mut opts = spdk_nvmf_subsystem_opts::default();
        unsafe {
            spdk_nvmf_subsystem_opts_init(
                spdk_nvmf_subtype_SPDK_NVMF_SUBTYPE_NVME,
                &mut opts,
                size_of::<spdk_nvmf_subsystem_opts>(),
            );
        }
        for (name, value, field) in [
            ("serial number", &self.serial_number, opts.sn.as_mut_slice()),
            ("model number", &self.model_number, opts.mn.as_mut_slice()),
        ] {
            if let Some(value) = value {
                if value.len() >= field.len() || !value.bytes().all(|b| (b' '..=b'~').contains(&b))
                {
                    return Err(Error::InvalidArgument(format!(
                        "{name} must be at most {} printable ASCII bytes",
                        field.len() - 1
                    )));
                }
                for (dest, byte) in field.iter_mut().zip(value.bytes().chain([0])) {
                    *dest = byte as std::ffi::c_char;
                }
            }
        }
        Ok(opts)
    }
}

/// NVMf namespace options.
#[derive(Debug, Default, Clone)]
pub struct NvmfNsOpts {
    /// Namespace ID (0 = auto-assign)
    pub nsid: u32,
    /// UUID (empty = auto-generate)
    pub uuid: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subsystem_identity_overrides_native_defaults_without_truncation() {
        let mut opts = NvmfSubsystemOpts {
            serial_number: Some("S".into()),
            model_number: Some("M".repeat(40)),
            ..Default::default()
        };
        let native = opts.to_native().unwrap();
        assert_eq!(&native.sn[..2], &[b'S' as std::ffi::c_char, 0]);
        assert_eq!(&native.mn[..40], &[b'M' as std::ffi::c_char; 40]);
        assert_eq!(native.mn[40], 0);

        opts.model_number.as_mut().unwrap().push('M');
        assert!(opts.to_native().is_err());
        opts.model_number = None;
        opts.serial_number = Some("S\0N".into());
        assert!(opts.to_native().is_err());
    }
}
