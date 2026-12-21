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
    /// `GUID_DEVINTERFACE_FERRYXMIC` {ff51a968-0857-486c-90f2-5d5280dd8bd1}.
    pub const INTERFACE_GUID: u128 = 0xff51a968_0857_486c_90f2_5d5280dd8bd1;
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
    use super::{contract, hardware_id_multi_sz, inf_names_ferryxmic};
    use anyhow::{bail, Context, Result};
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::path::{Path, PathBuf};
    use windows::core::{BOOL, GUID, PCWSTR};
    use windows::Win32::Devices::DeviceAndDriverInstallation::{
        DiUninstallDriverW, SetupDiCallClassInstaller, SetupDiCreateDeviceInfoList,
        SetupDiCreateDeviceInfoW, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo,
        SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW, SetupDiGetDeviceInstallParamsW,
        SetupDiGetDeviceInterfaceDetailW, SetupDiGetDeviceRegistryPropertyW, SetupDiGetINFClassW,
        SetupDiSetDeviceRegistryPropertyW, UpdateDriverForPlugAndPlayDevicesW, DICD_GENERATE_ID,
        DIF_REGISTERDEVICE, DIF_REMOVE, DIGCF_ALLCLASSES, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT,
        DIUNINSTALLDRIVER_FLAGS, DI_NEEDREBOOT, DI_NEEDRESTART, HDEVINFO, INSTALLFLAG_FORCE,
        MAX_CLASS_NAME_LEN, SPDRP_HARDWAREID, SP_DEVICE_INTERFACE_DATA,
        SP_DEVICE_INTERFACE_DETAIL_DATA_W, SP_DEVINFO_DATA, SP_DEVINSTALL_PARAMS_W,
    };
    use windows::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, HANDLE};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows::Win32::System::IO::DeviceIoControl;

    const INTERFACE_GUID: GUID = GUID::from_u128(contract::INTERFACE_GUID);
    const ERROR_NO_MORE_ITEMS: i32 = 259;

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

    /// Whether the driver's control interface is present.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum MicDriverProbe {
        NotInstalled,
        Installed {
            version: u32,
        },
        /// The interface exists but could not be opened or queried.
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

    /// An open handle on the FerryxMic control interface.
    pub struct FerryxMicDevice {
        handle: OwnedHandle,
    }

    impl FerryxMicDevice {
        /// Opens the first present FerryxMic interface; `Ok(None)` when the
        /// driver is not installed or its device is not started.
        pub fn open() -> Result<Option<Self>> {
            let Some(path) = interface_path()? else {
                return Ok(None);
            };
            let wide_path = wide(&path);
            // SAFETY: valid NUL-terminated path; the handle is owned below.
            let handle = unsafe {
                CreateFileW(
                    PCWSTR(wide_path.as_ptr()),
                    GENERIC_READ.0 | GENERIC_WRITE.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL,
                    None,
                )
            }
            .with_context(|| format!("opening FerryxMic interface {path}"))?;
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

    fn interface_path() -> Result<Option<String>> {
        // SAFETY: plain SetupAPI enumeration; the set is owned by the guard.
        let set = unsafe {
            SetupDiGetClassDevsW(
                Some(&INTERFACE_GUID as *const GUID),
                PCWSTR::null(),
                None,
                DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
            )
        }
        .context("SetupDiGetClassDevs(FerryxMic interface)")?;
        let set = DevInfoSet(set);

        let mut interface = SP_DEVICE_INTERFACE_DATA {
            cbSize: std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
            ..Default::default()
        };
        // SAFETY: `interface` is a correctly sized out-parameter.
        if unsafe { SetupDiEnumDeviceInterfaces(set.0, None, &INTERFACE_GUID, 0, &mut interface) }
            .is_err()
        {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_NO_MORE_ITEMS) {
                return Ok(None);
            }
            return Err(error).context("SetupDiEnumDeviceInterfaces(FerryxMic)");
        }

        let mut required = 0u32;
        // SAFETY: size query; failing with ERROR_INSUFFICIENT_BUFFER is expected.
        let _ = unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                set.0,
                &interface,
                None,
                0,
                Some(&mut required as *mut u32),
                None,
            )
        };
        let offset = std::mem::offset_of!(SP_DEVICE_INTERFACE_DETAIL_DATA_W, DevicePath);
        if (required as usize) <= offset {
            bail!("SetupDiGetDeviceInterfaceDetail reported size {required}");
        }
        // u64 storage keeps the detail struct aligned.
        let mut storage = vec![0u64; (required as usize).div_ceil(8)];
        let detail = storage
            .as_mut_ptr()
            .cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
        // SAFETY: `storage` holds at least `required` bytes, aligned for the struct.
        unsafe {
            (*detail).cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
            SetupDiGetDeviceInterfaceDetailW(set.0, &interface, Some(detail), required, None, None)
                .context("SetupDiGetDeviceInterfaceDetail(FerryxMic)")?;
        }
        let max_units = (required as usize - offset) / 2;
        // SAFETY: DevicePath is NUL-terminated within the `required` bytes.
        let units = unsafe {
            std::slice::from_raw_parts(
                storage.as_ptr().cast::<u8>().add(offset).cast::<u16>(),
                max_units,
            )
        };
        let len = units
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(units.len());
        Ok(Some(String::from_utf16_lossy(&units[..len])))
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
    pub fn install_mic_driver(inf: &Path) -> Result<InstallOutcome> {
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

    /// Removes every FerryxMic devnode and driver package. Needs administrator
    /// rights when anything is installed; a no-op otherwise.
    pub fn uninstall_mic_driver() -> Result<UninstallOutcome> {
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

        let guid = HEADER
            .split("DEFINE_GUID(GUID_DEVINTERFACE_FERRYXMIC,")
            .nth(1)
            .and_then(|rest| rest.split(");").next())
            .expect("GUID_DEVINTERFACE_FERRYXMIC definition");
        let parts: Vec<u128> = guid
            .split(',')
            .map(|part| u128::from_str_radix(part.trim().trim_start_matches("0x"), 16).unwrap())
            .collect();
        assert_eq!(parts.len(), 11);
        let mut value = (parts[0] << 96) | (parts[1] << 80) | (parts[2] << 64);
        for (index, byte) in parts[3..].iter().enumerate() {
            value |= byte << (56 - 8 * index);
        }
        assert_eq!(value, contract::INTERFACE_GUID);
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
