//! Windows FerryxMic virtual microphone: driver install/uninstall through
//! SetupAPI and the IOCTL feeder that writes 10 ms frames into it.
//!
//! The kernel driver lives in `drivers/windows/FerryxMic`. Its user-mode
//! contract is `drivers/windows/FerryxMic/inc/ferryxmic_ioctl.h`; the constants
//! in [`contract`] mirror it and a test parses the header so the two cannot
//! drift apart.
//!
//! Install creates the root-enumerated devnode `Root\FerryxMic`
//! (`SetupDiCreateDeviceInfo` + `SPDRP_HARDWAREID` + `DIF_REGISTERDEVICE`) and
//! binds the INF with `UpdateDriverForPlugAndPlayDevices`. Uninstall removes
//! every such devnode (`DIF_REMOVE`) and every driver-store package whose INF
//! names that hardware ID (`DiUninstallDriver`). Both are idempotent.

/// The driver contract, kept in step with `inc/ferryxmic_ioctl.h`.
pub mod contract {
    /// `FERRYXMIC_CONTROL_WIN32_PATH`: the driver's non-PnP control device.
    pub const CONTROL_PATH: &str = r"\\.\FerryxMicControl";
    pub const HARDWARE_ID: &str = "Root\\FerryxMic";
    pub const SAMPLE_RATE: u32 = 48_000;
    pub const FRAME_SAMPLES: usize = 480;
    pub const FRAME_BYTES: usize = FRAME_SAMPLES * 4;
    pub const RING_SAMPLES: usize = (SAMPLE_RATE / 5) as usize;
    pub const DRIVER_VERSION: u32 = 1;

    const FILE_DEVICE_UNKNOWN: u32 = 0x22;
    const METHOD_BUFFERED: u32 = 0;
    const FILE_READ_DATA: u32 = 1;
    const FILE_WRITE_DATA: u32 = 2;

    /// `CTL_CODE` from `devioctl.h`.
    pub const fn ctl_code(device_type: u32, function: u32, method: u32, access: u32) -> u32 {
        (device_type << 16) | (access << 14) | (function << 2) | method
    }

    pub const IOCTL_WRITE: u32 =
        ctl_code(FILE_DEVICE_UNKNOWN, 0x800, METHOD_BUFFERED, FILE_WRITE_DATA);
    pub const IOCTL_VERSION: u32 =
        ctl_code(FILE_DEVICE_UNKNOWN, 0x801, METHOD_BUFFERED, FILE_READ_DATA);

    /// `ERROR_INVALID_USER_BUFFER`, what `STATUS_INVALID_BUFFER_SIZE` maps to.
    pub const ERROR_WRONG_FRAME_SIZE: i32 = 1784;
    /// `ERROR_INSUFFICIENT_BUFFER`, what `STATUS_BUFFER_TOO_SMALL` maps to.
    pub const ERROR_OUTPUT_TOO_SMALL: i32 = 122;
    /// `ERROR_DEVICE_REMOVED`, what `STATUS_DEVICE_REMOVED` maps to: the
    /// driver was stopped or reinstalled after this handle was opened, and
    /// only a newly opened handle reaches the device again.
    pub const ERROR_DEVICE_REMOVED: i32 = 1617;
}

/// What the host's sink needs from an open control device.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) trait MicControlDevice: Send {
    fn write_frame(&self, frame: &[f32; contract::FRAME_SAMPLES]) -> std::io::Result<()>;
    fn version(&self) -> std::io::Result<u32>;
}

/// Opens the control device: `Ok(None)` when the driver is not installed.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) type OpenControlDevice<D> = Box<dyn FnMut() -> Result<Option<D>, String> + Send>;

/// The Windows virtual microphone as the host mixer sees it: one control
/// handle written every 10 ms. A handle the driver invalidated (reinstall or
/// update) is replaced at once, so the uplink survives a driver update.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) struct ControlDeviceSink<D> {
    open: OpenControlDevice<D>,
    device: Option<D>,
    state: ferryx_rd_proto::MicSinkState,
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
impl<D: MicControlDevice> ControlDeviceSink<D> {
    pub(crate) fn open_with(open: OpenControlDevice<D>) -> Self {
        let mut sink = Self {
            open,
            device: None,
            state: ferryx_rd_proto::MicSinkState::Failed,
        };
        sink.connect();
        sink
    }

    fn connect(&mut self) {
        use ferryx_rd_proto::MicSinkState;
        self.device = None;
        self.state = match (self.open)() {
            Ok(None) => MicSinkState::NotInstalled,
            Ok(Some(device)) => match device.version() {
                Ok(version) if version < contract::DRIVER_VERSION => MicSinkState::NeedsUpdate,
                Ok(_) => {
                    self.device = Some(device);
                    MicSinkState::Ready
                }
                Err(error) => {
                    tracing::warn!(%error, "FerryxMic version query failed");
                    MicSinkState::Failed
                }
            },
            Err(error) => {
                tracing::warn!(%error, "opening FerryxMic failed");
                MicSinkState::Failed
            }
        };
    }
}

impl<D: MicControlDevice> crate::virtual_mic::VirtualMicSink for ControlDeviceSink<D> {
    fn write_10ms(&mut self, pcm: &[f32; contract::FRAME_SAMPLES]) {
        let Some(device) = &self.device else {
            return;
        };
        let error = match device.write_frame(pcm) {
            Ok(()) => return,
            Err(error) => error,
        };
        if error.raw_os_error() == Some(contract::ERROR_DEVICE_REMOVED) {
            self.connect();
            if let Some(device) = &self.device {
                if let Err(error) = device.write_frame(pcm) {
                    tracing::warn!(%error, "FerryxMic write failed after reopening");
                    self.device = None;
                    self.state = ferryx_rd_proto::MicSinkState::Failed;
                }
            }
            return;
        }
        tracing::warn!(%error, "FerryxMic write failed");
        self.device = None;
        self.state = ferryx_rd_proto::MicSinkState::Failed;
    }

    fn state(&self) -> ferryx_rd_proto::MicSinkState {
        self.state
    }
}

/// `REG_MULTI_SZ` bytes (UTF-16LE, double NUL) for `SPDRP_HARDWAREID`.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn hardware_id_multi_sz() -> Vec<u8> {
    contract::HARDWARE_ID
        .encode_utf16()
        .chain([0, 0])
        .flat_map(u16::to_le_bytes)
        .collect()
}

/// True when the INF text (UTF-16LE with BOM, or ANSI/UTF-8) installs the
/// FerryxMic hardware ID outside a comment. Used to find the published
/// `oem*.inf` copies and to refuse a wrong INF before installing.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn inf_names_ferryxmic(bytes: &[u8]) -> bool {
    let text = if bytes.starts_with(&[0xFF, 0xFE]) {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    };
    let needle = contract::HARDWARE_ID.to_ascii_lowercase();
    text.lines().any(|line| {
        let code = line.split(';').next().unwrap_or("");
        code.to_ascii_lowercase()
            .split(|c: char| c == ',' || c == '=' || c.is_whitespace())
            .any(|token| token == needle)
    })
}

#[cfg(target_os = "windows")]
pub use imp::*;

#[cfg(target_os = "windows")]
mod imp {
    use super::{
        contract, hardware_id_multi_sz, inf_names_ferryxmic, ControlDeviceSink, MicControlDevice,
    };
    use crate::virtual_mic::MicInstallError;
    use anyhow::{bail, Context, Result};
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::path::{Path, PathBuf};
    use windows::core::{BOOL, GUID, PCWSTR};
    use windows::Win32::Devices::DeviceAndDriverInstallation::{
        DiUninstallDriverW, SetupDiCallClassInstaller, SetupDiCreateDeviceInfoList,
        SetupDiCreateDeviceInfoW, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo,
        SetupDiGetClassDevsW, SetupDiGetDeviceInstallParamsW, SetupDiGetDeviceRegistryPropertyW,
        SetupDiGetINFClassW, SetupDiSetDeviceRegistryPropertyW, UpdateDriverForPlugAndPlayDevicesW,
        DICD_GENERATE_ID, DIF_REGISTERDEVICE, DIF_REMOVE, DIGCF_ALLCLASSES,
        DIUNINSTALLDRIVER_FLAGS, DI_NEEDREBOOT, DI_NEEDRESTART, HDEVINFO, INSTALLFLAG_FORCE,
        MAX_CLASS_NAME_LEN, SPDRP_HARDWAREID, SP_DEVINFO_DATA, SP_DEVINSTALL_PARAMS_W,
    };
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, GENERIC_READ, GENERIC_WRITE, HANDLE};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows::Win32::System::IO::DeviceIoControl;

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn wide_path(path: &Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    /// Owns an `HDEVINFO` and destroys it on drop.
    struct DevInfoSet(HDEVINFO);

    impl Drop for DevInfoSet {
        fn drop(&mut self) {
            // SAFETY: the set was returned by SetupAPI and is destroyed once.
            unsafe {
                let _ = SetupDiDestroyDeviceInfoList(self.0);
            }
        }
    }

    fn devinfo_data() -> SP_DEVINFO_DATA {
        SP_DEVINFO_DATA {
            cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32,
            ..Default::default()
        }
    }

    /// What `--install-mic-driver` did.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct InstallOutcome {
        /// False when a FerryxMic devnode already existed and was updated.
        pub created_devnode: bool,
        pub reboot_required: bool,
    }

    impl InstallOutcome {
        pub fn describe(&self) -> String {
            let action = if self.created_devnode {
                "Installed FerryxMic"
            } else {
                "Updated FerryxMic"
            };
            if self.reboot_required {
                format!("{action}; restart Windows to finish")
            } else {
                action.to_string()
            }
        }
    }

    /// What `--uninstall-mic-driver` did.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct UninstallOutcome {
        pub removed_devnodes: usize,
        /// Published names (`oemNN.inf`) of the removed driver packages.
        pub removed_packages: Vec<String>,
        pub reboot_required: bool,
    }

    impl UninstallOutcome {
        pub fn removed_anything(&self) -> bool {
            self.removed_devnodes > 0 || !self.removed_packages.is_empty()
        }

        pub fn describe(&self) -> String {
            if !self.removed_anything() {
                return "FerryxMic is not installed".to_string();
            }
            let mut text = format!(
                "Removed FerryxMic ({} device(s), {} driver package(s))",
                self.removed_devnodes,
                self.removed_packages.len()
            );
            if self.reboot_required {
                text.push_str("; restart Windows to finish");
            }
            text
        }
    }

    /// Whether the driver's control device is present.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum MicDriverProbe {
        NotInstalled,
        Installed {
            version: u32,
        },
        /// The control device exists but could not be opened or queried.
        Failed(String),
    }

    /// Cheap check used by the host: no device is created.
    pub fn probe() -> MicDriverProbe {
        match FerryxMicDevice::open() {
            Ok(None) => MicDriverProbe::NotInstalled,
            Ok(Some(device)) => match device.version() {
                Ok(version) => MicDriverProbe::Installed { version },
                Err(error) => MicDriverProbe::Failed(format!("version query: {error}")),
            },
            Err(error) => MicDriverProbe::Failed(format!("{error:#}")),
        }
    }

    /// The virtual microphone's state as `MicStatus` reports it.
    pub fn probe_sink_state() -> ferryx_rd_proto::MicSinkState {
        use ferryx_rd_proto::MicSinkState;
        match probe() {
            MicDriverProbe::NotInstalled => MicSinkState::NotInstalled,
            MicDriverProbe::Installed { version } if version < contract::DRIVER_VERSION => {
                MicSinkState::NeedsUpdate
            }
            MicDriverProbe::Installed { .. } => MicSinkState::Ready,
            MicDriverProbe::Failed(error) => {
                tracing::warn!(%error, "FerryxMic probe failed");
                MicSinkState::Failed
            }
        }
    }

    /// Opens the virtual microphone for the host mixer.
    pub fn open_sink() -> Box<dyn crate::virtual_mic::VirtualMicSink> {
        Box::new(ControlDeviceSink::open_with(Box::new(|| {
            FerryxMicDevice::open().map_err(|error| format!("{error:#}"))
        })))
    }

    impl MicControlDevice for FerryxMicDevice {
        fn write_frame(&self, frame: &[f32; contract::FRAME_SAMPLES]) -> io::Result<()> {
            FerryxMicDevice::write_frame(self, frame)
        }

        fn version(&self) -> io::Result<u32> {
            FerryxMicDevice::version(self)
        }
    }

    /// An open handle on the FerryxMic control device.
    pub struct FerryxMicDevice {
        handle: OwnedHandle,
    }

    impl FerryxMicDevice {
        /// Opens the FerryxMic control device; `Ok(None)` when the
        /// driver is not installed or its device is not started.
        pub fn open() -> Result<Option<Self>> {
            let wide_path = wide(contract::CONTROL_PATH);
            // SAFETY: valid NUL-terminated path; the handle is owned below.
            let opened = unsafe {
                CreateFileW(
                    PCWSTR(wide_path.as_ptr()),
                    GENERIC_READ.0 | GENERIC_WRITE.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL,
                    None,
                )
            };
            let handle = match opened {
                Ok(handle) => handle,
                Err(error) if error.code() == ERROR_FILE_NOT_FOUND.to_hresult() => return Ok(None),
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("opening {}", contract::CONTROL_PATH))
                }
            };
            // SAFETY: CreateFileW returned a fresh handle that nothing else owns.
            let handle = unsafe { OwnedHandle::from_raw_handle(handle.0) };
            Ok(Some(Self { handle }))
        }

        /// Sends one raw IOCTL and returns the bytes written to `output`.
        pub fn ioctl(&self, code: u32, input: &[u8], output: &mut [u8]) -> io::Result<u32> {
            let mut returned = 0u32;
            // SAFETY: buffers are valid for their lengths for the whole call.
            let result = unsafe {
                DeviceIoControl(
                    HANDLE(self.handle.as_raw_handle()),
                    code,
                    (!input.is_empty()).then_some(input.as_ptr().cast()),
                    input.len() as u32,
                    (!output.is_empty()).then_some(output.as_mut_ptr().cast()),
                    output.len() as u32,
                    Some(&mut returned as *mut u32),
                    None,
                )
            };
            match result {
                Ok(()) => Ok(returned),
                Err(_) => Err(io::Error::last_os_error()),
            }
        }

        /// Writes one 10 ms frame (48 kHz mono f32).
        pub fn write_frame(&self, frame: &[f32; contract::FRAME_SAMPLES]) -> io::Result<()> {
            let mut bytes = [0u8; contract::FRAME_BYTES];
            for (chunk, sample) in bytes.chunks_exact_mut(4).zip(frame) {
                chunk.copy_from_slice(&sample.to_le_bytes());
            }
            self.ioctl(contract::IOCTL_WRITE, &bytes, &mut [])
                .map(|_| ())
        }

        /// The driver's `FERRYXMIC_DRIVER_VERSION`.
        pub fn version(&self) -> io::Result<u32> {
            let mut out = [0u8; 4];
            let returned = self.ioctl(contract::IOCTL_VERSION, &[], &mut out)?;
            if returned != 4 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("version IOCTL returned {returned} bytes"),
                ));
            }
            Ok(u32::from_le_bytes(out))
        }
    }

    /// Every devnode (present or not) whose hardware IDs include `Root\FerryxMic`.
    fn ferryxmic_devnodes() -> Result<(DevInfoSet, Vec<SP_DEVINFO_DATA>)> {
        let enumerator = wide("ROOT");
        // SAFETY: plain SetupAPI enumeration; the set is owned by the guard.
        let set = unsafe {
            SetupDiGetClassDevsW(None, PCWSTR(enumerator.as_ptr()), None, DIGCF_ALLCLASSES)
        }
        .context("SetupDiGetClassDevs(ROOT)")?;
        let set = DevInfoSet(set);
        let wanted = contract::HARDWARE_ID.to_ascii_lowercase();
        let mut found = Vec::new();
        for index in 0.. {
            let mut data = devinfo_data();
            // SAFETY: `data` is a correctly sized out-parameter.
            if unsafe { SetupDiEnumDeviceInfo(set.0, index, &mut data) }.is_err() {
                break;
            }
            let mut buffer = [0u8; 2048];
            // SAFETY: `buffer` is writable for its length.
            let read = unsafe {
                SetupDiGetDeviceRegistryPropertyW(
                    set.0,
                    &data,
                    SPDRP_HARDWAREID,
                    None,
                    Some(&mut buffer),
                    None,
                )
            };
            if read.is_err() {
                // Devices without hardware IDs (or longer lists) are not ours.
                continue;
            }
            let units: Vec<u16> = buffer
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .collect();
            let matches = units
                .split(|&unit| unit == 0)
                .take_while(|id| !id.is_empty())
                .any(|id| String::from_utf16_lossy(id).to_ascii_lowercase() == wanted);
            if matches {
                found.push(data);
            }
        }
        Ok((set, found))
    }

    fn needs_reboot(set: &DevInfoSet, data: &SP_DEVINFO_DATA) -> bool {
        let mut params = SP_DEVINSTALL_PARAMS_W {
            cbSize: std::mem::size_of::<SP_DEVINSTALL_PARAMS_W>() as u32,
            ..Default::default()
        };
        // SAFETY: `params` is a correctly sized out-parameter.
        unsafe {
            SetupDiGetDeviceInstallParamsW(set.0, Some(data as *const SP_DEVINFO_DATA), &mut params)
        }
        .is_ok()
            && (params.Flags.0 & (DI_NEEDREBOOT.0 | DI_NEEDRESTART.0)) != 0
    }

    fn remove_devnode(set: &DevInfoSet, data: &SP_DEVINFO_DATA) -> Result<bool> {
        // SAFETY: `data` belongs to `set`.
        unsafe {
            SetupDiCallClassInstaller(DIF_REMOVE, set.0, Some(data as *const SP_DEVINFO_DATA))
        }
        .context("removing the FerryxMic device (DIF_REMOVE)")?;
        Ok(needs_reboot(set, data))
    }

    /// Published driver-store INFs (`%SystemRoot%\INF\oem*.inf`) that install FerryxMic.
    fn ferryxmic_packages() -> Result<Vec<PathBuf>> {
        let root = std::env::var_os("SystemRoot")
            .or_else(|| std::env::var_os("windir"))
            .context("SystemRoot is not set")?;
        let dir = PathBuf::from(root).join("INF");
        let mut found = Vec::new();
        for entry in
            std::fs::read_dir(&dir).with_context(|| format!("listing {}", dir.display()))?
        {
            let path = entry?.path();
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            if !(name.starts_with("oem") && name.ends_with(".inf")) {
                continue;
            }
            // An INF this process cannot read is not one it installed.
            if let Ok(bytes) = std::fs::read(&path) {
                if inf_names_ferryxmic(&bytes) {
                    found.push(path);
                }
            }
        }
        found.sort();
        Ok(found)
    }

    /// Installs or updates FerryxMic from `inf`. Needs administrator rights.
    pub fn install_mic_driver(inf: &Path) -> Result<InstallOutcome, MicInstallError> {
        install(inf).map_err(|error| classify_install_error(&error))
    }

    /// Removes every FerryxMic devnode and driver package. Needs administrator
    /// rights when anything is installed; a no-op otherwise.
    pub fn uninstall_mic_driver() -> Result<UninstallOutcome, MicInstallError> {
        uninstall().map_err(|error| classify_install_error(&error))
    }

    /// The typed kind behind an install or uninstall failure: the first OS
    /// error code in the chain decides it.
    fn classify_install_error(error: &anyhow::Error) -> MicInstallError {
        let detail = format!("{error:#}");
        for cause in error.chain() {
            if let Some(os) = cause.downcast_ref::<windows::core::Error>() {
                return MicInstallError::from_windows_code(os.code().0, detail);
            }
            if let Some(raw) = cause
                .downcast_ref::<io::Error>()
                .and_then(io::Error::raw_os_error)
            {
                return MicInstallError::from_windows_code(raw, detail);
            }
        }
        MicInstallError::Failed(detail)
    }

    fn install(inf: &Path) -> Result<InstallOutcome> {
        let inf = std::fs::canonicalize(inf)
            .with_context(|| format!("FerryxMic INF {} not found", inf.display()))?;
        let bytes = std::fs::read(&inf).with_context(|| format!("reading {}", inf.display()))?;
        if !inf_names_ferryxmic(&bytes) {
            bail!(
                "{} does not install {}",
                inf.display(),
                contract::HARDWARE_ID
            );
        }
        let inf_wide = wide_path(&inf);

        let mut class_guid = GUID::zeroed();
        let mut class_name = [0u16; MAX_CLASS_NAME_LEN as usize];
        // SAFETY: out-parameters are valid for their lengths.
        unsafe {
            SetupDiGetINFClassW(
                PCWSTR(inf_wide.as_ptr()),
                &mut class_guid,
                &mut class_name,
                None,
            )
        }
        .with_context(|| format!("reading the class of {}", inf.display()))?;

        let (_existing_set, existing) = ferryxmic_devnodes()?;
        let mut created: Option<(DevInfoSet, SP_DEVINFO_DATA)> = None;
        if existing.is_empty() {
            // SAFETY: the new set is owned by the guard.
            let set = DevInfoSet(
                unsafe { SetupDiCreateDeviceInfoList(Some(&class_guid as *const GUID), None) }
                    .context("SetupDiCreateDeviceInfoList")?,
            );
            let mut data = devinfo_data();
            // SAFETY: class name is NUL-terminated; `data` is an out-parameter.
            unsafe {
                SetupDiCreateDeviceInfoW(
                    set.0,
                    PCWSTR(class_name.as_ptr()),
                    &class_guid,
                    PCWSTR::null(),
                    None,
                    DICD_GENERATE_ID,
                    Some(&mut data as *mut SP_DEVINFO_DATA),
                )
            }
            .context("SetupDiCreateDeviceInfo(FerryxMic)")?;
            let ids = hardware_id_multi_sz();
            // SAFETY: `data` belongs to `set`; `ids` is a valid REG_MULTI_SZ.
            unsafe {
                SetupDiSetDeviceRegistryPropertyW(set.0, &mut data, SPDRP_HARDWAREID, Some(&ids))
            }
            .context("setting the FerryxMic hardware ID")?;
            // SAFETY: `data` belongs to `set`.
            unsafe {
                SetupDiCallClassInstaller(
                    DIF_REGISTERDEVICE,
                    set.0,
                    Some(&data as *const SP_DEVINFO_DATA),
                )
            }
            .context("registering the FerryxMic device (DIF_REGISTERDEVICE)")?;
            created = Some((set, data));
        }

        let hardware_id = wide(contract::HARDWARE_ID);
        let mut reboot = BOOL(0);
        // SAFETY: both strings are NUL-terminated; `reboot` is an out-parameter.
        let update = unsafe {
            UpdateDriverForPlugAndPlayDevicesW(
                None,
                PCWSTR(hardware_id.as_ptr()),
                PCWSTR(inf_wide.as_ptr()),
                INSTALLFLAG_FORCE,
                Some(&mut reboot as *mut BOOL),
            )
        };
        if let Err(error) = update {
            let error = anyhow::Error::from(error).context(format!(
                "installing {} for {}",
                inf.display(),
                contract::HARDWARE_ID
            ));
            // A failed first install must not leave a driverless devnode behind.
            if let Some((set, data)) = &created {
                if let Err(rollback) = remove_devnode(set, data) {
                    return Err(error.context(format!("rollback also failed: {rollback:#}")));
                }
            }
            return Err(error);
        }

        Ok(InstallOutcome {
            created_devnode: created.is_some(),
            reboot_required: reboot.as_bool(),
        })
    }

    fn uninstall() -> Result<UninstallOutcome> {
        let mut outcome = UninstallOutcome {
            removed_devnodes: 0,
            removed_packages: Vec::new(),
            reboot_required: false,
        };

        let (set, devnodes) = ferryxmic_devnodes()?;
        for data in &devnodes {
            outcome.reboot_required |= remove_devnode(&set, data)?;
            outcome.removed_devnodes += 1;
        }
        drop(set);

        for package in ferryxmic_packages()? {
            let wide_package = wide_path(&package);
            let mut reboot = BOOL(0);
            // SAFETY: NUL-terminated path; `reboot` is an out-parameter.
            unsafe {
                DiUninstallDriverW(
                    None,
                    PCWSTR(wide_package.as_ptr()),
                    DIUNINSTALLDRIVER_FLAGS(0),
                    Some(&mut reboot as *mut BOOL),
                )
            }
            .with_context(|| format!("removing driver package {}", package.display()))?;
            outcome.reboot_required |= reboot.as_bool();
            outcome.removed_packages.push(
                package
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            );
        }

        Ok(outcome)
    }

    /// Whether any FerryxMic devnode or driver package exists.
    pub fn is_installed() -> Result<bool> {
        Ok(!ferryxmic_devnodes()?.1.is_empty() || !ferryxmic_packages()?.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::{contract, hardware_id_multi_sz, inf_names_ferryxmic};
    use super::{ControlDeviceSink, MicControlDevice};
    use crate::virtual_mic::VirtualMicSink;
    use ferryx_rd_proto::MicSinkState;
    use std::io;
    use std::sync::{Arc, Mutex};

    /// A control handle whose writes fail with `ERROR_DEVICE_REMOVED` after
    /// `stale_after` frames, like a handle opened before a driver reinstall.
    struct FakeDevice {
        generation: usize,
        version: u32,
        stale_after: Option<usize>,
        writes: Arc<Mutex<Vec<usize>>>,
    }

    impl MicControlDevice for FakeDevice {
        fn write_frame(&self, _frame: &[f32; contract::FRAME_SAMPLES]) -> io::Result<()> {
            let mut writes = self.writes.lock().unwrap();
            let written = writes.iter().filter(|&&g| g == self.generation).count();
            if self.stale_after.is_some_and(|limit| written >= limit) {
                return Err(io::Error::from_raw_os_error(contract::ERROR_DEVICE_REMOVED));
            }
            writes.push(self.generation);
            Ok(())
        }

        fn version(&self) -> io::Result<u32> {
            Ok(self.version)
        }
    }

    #[test]
    fn mic_sink_reopens_the_control_device_after_device_removed() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let opens = Arc::new(Mutex::new(0usize));
        let (open_writes, open_count) = (Arc::clone(&writes), Arc::clone(&opens));
        let mut sink = ControlDeviceSink::open_with(Box::new(move || {
            let mut count = open_count.lock().unwrap();
            *count += 1;
            Ok(Some(FakeDevice {
                generation: *count,
                version: contract::DRIVER_VERSION,
                // The first handle goes stale after two frames.
                stale_after: (*count == 1).then_some(2),
                writes: Arc::clone(&open_writes),
            }))
        }));
        assert_eq!(sink.state(), MicSinkState::Ready);
        for _ in 0..4 {
            sink.write_10ms(&[0.0; contract::FRAME_SAMPLES]);
        }
        assert_eq!(sink.state(), MicSinkState::Ready);
        assert_eq!(*opens.lock().unwrap(), 2);
        // No frame was lost: the one that hit the stale handle went out again.
        assert_eq!(*writes.lock().unwrap(), vec![1, 1, 2, 2]);
    }

    #[test]
    fn mic_sink_reports_a_driver_removed_for_good_as_not_installed() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let mut opened = false;
        let open_writes = Arc::clone(&writes);
        let mut sink = ControlDeviceSink::open_with(Box::new(move || {
            if std::mem::replace(&mut opened, true) {
                return Ok(None);
            }
            Ok(Some(FakeDevice {
                generation: 1,
                version: contract::DRIVER_VERSION,
                stale_after: Some(0),
                writes: Arc::clone(&open_writes),
            }))
        }));
        assert_eq!(sink.state(), MicSinkState::Ready);
        sink.write_10ms(&[0.0; contract::FRAME_SAMPLES]);
        assert_eq!(sink.state(), MicSinkState::NotInstalled);
        sink.write_10ms(&[0.0; contract::FRAME_SAMPLES]);
        assert!(writes.lock().unwrap().is_empty());
    }

    #[test]
    fn mic_sink_reports_missing_and_outdated_drivers() {
        let missing = ControlDeviceSink::<FakeDevice>::open_with(Box::new(|| Ok(None)));
        assert_eq!(missing.state(), MicSinkState::NotInstalled);
        let writes = Arc::new(Mutex::new(Vec::new()));
        let outdated = ControlDeviceSink::open_with(Box::new(move || {
            Ok(Some(FakeDevice {
                generation: 1,
                version: contract::DRIVER_VERSION - 1,
                stale_after: None,
                writes: Arc::clone(&writes),
            }))
        }));
        assert_eq!(outdated.state(), MicSinkState::NeedsUpdate);
        let broken =
            ControlDeviceSink::<FakeDevice>::open_with(Box::new(|| Err("access denied".into())));
        assert_eq!(broken.state(), MicSinkState::Failed);
    }

    const HEADER: &str =
        include_str!("../../../../drivers/windows/FerryxMic/inc/ferryxmic_ioctl.h");
    const INX: &str = include_str!("../../../../drivers/windows/FerryxMic/FerryxMic.inx");

    fn define(name: &str) -> String {
        HEADER
            .lines()
            .find_map(|line| {
                let rest = line.trim().strip_prefix("#define ")?;
                let (key, value) = rest.split_once(char::is_whitespace)?;
                (key == name).then(|| value.split("//").next().unwrap_or("").trim().to_string())
            })
            .unwrap_or_else(|| panic!("{name} is not defined in ferryxmic_ioctl.h"))
    }

    #[test]
    fn ctl_code_matches_devioctl() {
        // CTL_CODE(FILE_DEVICE_UNKNOWN, 0x800, METHOD_BUFFERED, FILE_WRITE_DATA)
        assert_eq!(contract::IOCTL_WRITE, 0x0022_A000);
        // CTL_CODE(FILE_DEVICE_UNKNOWN, 0x801, METHOD_BUFFERED, FILE_READ_DATA)
        assert_eq!(contract::IOCTL_VERSION, 0x0022_6004);
    }

    #[test]
    fn contract_matches_the_driver_header() {
        let normalized = HEADER.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(normalized.contains(
            r"#define IOCTL_FERRYXMIC_WRITE \ CTL_CODE(FERRYXMIC_DEVICE_TYPE, 0x800, METHOD_BUFFERED, FILE_WRITE_DATA)"
        ));
        assert!(normalized.contains(
            r"#define IOCTL_FERRYXMIC_VERSION \ CTL_CODE(FERRYXMIC_DEVICE_TYPE, 0x801, METHOD_BUFFERED, FILE_READ_DATA)"
        ));
        assert_eq!(define("FERRYXMIC_DEVICE_TYPE"), "FILE_DEVICE_UNKNOWN");
        assert_eq!(
            define("FERRYXMIC_SAMPLE_RATE"),
            contract::SAMPLE_RATE.to_string()
        );
        assert_eq!(
            define("FERRYXMIC_FRAME_SAMPLES"),
            contract::FRAME_SAMPLES.to_string()
        );
        assert_eq!(
            define("FERRYXMIC_FRAME_BYTES"),
            "(FERRYXMIC_FRAME_SAMPLES * 4)"
        );
        assert_eq!(
            define("FERRYXMIC_RING_SAMPLES"),
            "(FERRYXMIC_SAMPLE_RATE / 5)"
        );
        assert_eq!(contract::RING_SAMPLES, 9_600);
        assert_eq!(
            define("FERRYXMIC_DRIVER_VERSION"),
            contract::DRIVER_VERSION.to_string()
        );
        assert_eq!(define("FERRYXMIC_HARDWARE_ID"), r#"L"Root\\FerryxMic""#);

        let path = HEADER
            .split("#define FERRYXMIC_CONTROL_WIN32_PATH")
            .nth(1)
            .and_then(|rest| rest.split('"').nth(1))
            .expect("FERRYXMIC_CONTROL_WIN32_PATH definition");
        // The header spells the C literal L"\\\\.\\FerryxMicControl".
        assert_eq!(path.replace("\\\\", "\\"), contract::CONTROL_PATH);
    }

    #[test]
    fn hardware_id_is_a_double_nul_multi_sz() {
        let bytes = hardware_id_multi_sz();
        let units: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        assert_eq!(&units[units.len() - 2..], &[0, 0]);
        assert_eq!(
            String::from_utf16(&units[..units.len() - 2]).unwrap(),
            contract::HARDWARE_ID
        );
    }

    #[test]
    fn the_shipped_inx_installs_the_hardware_id() {
        assert!(inf_names_ferryxmic(INX.as_bytes()));
    }

    #[test]
    fn inf_matching_reads_utf16_and_ignores_comments_and_lookalikes() {
        let line = "%Desc% = Inst, ROOT\\FERRYXMIC\r\n";
        let mut utf16 = vec![0xFF, 0xFE];
        utf16.extend(line.encode_utf16().flat_map(u16::to_le_bytes));
        assert!(inf_names_ferryxmic(&utf16));

        assert!(!inf_names_ferryxmic(
            b"; Root\\FerryxMic is only mentioned here\r\n"
        ));
        assert!(!inf_names_ferryxmic(
            b"%Desc% = Inst, Root\\FerryxMicrophone\r\n"
        ));
        assert!(!inf_names_ferryxmic(
            b"%Desc% = Inst, Root\\sysvad_ComponentizedAudioSample\r\n"
        ));
    }
}
