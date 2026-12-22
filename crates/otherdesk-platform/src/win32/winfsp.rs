//! Another computer's drives as a drive here, through WinFsp
//! (<https://winfsp.dev>): a file system driver that hands every file
//! operation on the drive to this process, which asks the other computer.
//!
//! WinFsp is installed separately; its DLL is loaded when the first drive is
//! mounted, so Otherdesk builds and runs without it (and stays under its own
//! license: WinFsp's exception for open-source programs covers using it this
//! way). The structures below follow WinFsp 2's `winfsp.h` and `fsctl.h`.

#![allow(unsafe_code)]

use std::collections::HashMap;
use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use otherdesk_proto::{FsError, FsInfo, FsOk, FsOp};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateDirectoryW, FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAGS_AND_ATTRIBUTES, FileDispositionInfo, GetDiskFreeSpaceExW, GetDriveTypeW,
    GetFileInformationByHandle, GetLogicalDrives, GetVolumeInformationW, SetFileAttributesW,
    SetFileInformationByHandle,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::{PCSTR, PCWSTR, PWSTR};

use super::sidebar;
use crate::drives::{DriveMounter, DriveSource, MountedDrive};
use crate::{PlatformError, Result};

/// The file system name our drives report, which is also how we tell them
/// from this computer's own drives.
const FS_NAME: &str = "Otherdesk";

#[cfg(target_arch = "aarch64")]
const DLL: &str = "winfsp-a64.dll";
#[cfg(not(target_arch = "aarch64"))]
const DLL: &str = "winfsp-x64.dll";

type NtStatus = i32;

const STATUS_SUCCESS: NtStatus = 0;
const STATUS_BUFFER_OVERFLOW: NtStatus = 0x8000_0005_u32 as i32;
const STATUS_END_OF_FILE: NtStatus = 0xC000_0011_u32 as i32;
const STATUS_ACCESS_DENIED: NtStatus = 0xC000_0022_u32 as i32;
const STATUS_OBJECT_NAME_NOT_FOUND: NtStatus = 0xC000_0034_u32 as i32;
const STATUS_OBJECT_NAME_COLLISION: NtStatus = 0xC000_0035_u32 as i32;
const STATUS_SHARING_VIOLATION: NtStatus = 0xC000_0043_u32 as i32;
const STATUS_DISK_FULL: NtStatus = 0xC000_007F_u32 as i32;
const STATUS_FILE_IS_A_DIRECTORY: NtStatus = 0xC000_00BA_u32 as i32;
const STATUS_UNEXPECTED_IO_ERROR: NtStatus = 0xC000_00E9_u32 as i32;
const STATUS_DIRECTORY_NOT_EMPTY: NtStatus = 0xC000_0101_u32 as i32;
const STATUS_NOT_A_DIRECTORY: NtStatus = 0xC000_0103_u32 as i32;

const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
const FILE_ATTRIBUTE_SYSTEM: u32 = 0x4;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
/// Marks a link, both in what the other computer says of a file and in what
/// we tell Windows.
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
/// The kind of link we say they are. Programs that delete, copy or search
/// folders know not to go into one.
const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
const INVALID_FILE_ATTRIBUTES: u32 = u32::MAX;

const FILE_DIRECTORY_FILE: u32 = 0x1;
const FILE_NON_DIRECTORY_FILE: u32 = 0x40;
const FILE_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const FILE_WRITE_DATA: u32 = 0x2;
const FILE_APPEND_DATA: u32 = 0x4;
const CLEANUP_DELETE: u32 = 0x1;

const DRIVE_CDROM: u32 = 5;

/// How long a folder's listing answers questions about what is in it, so
/// that Explorer looking at every file of a folder (and for `desktop.ini`
/// in it) doesn't cross the network each time.
const LISTING_FRESH: Duration = Duration::from_secs(3);
/// How long the same listing is given again to someone who lists the folder
/// once more.
const LISTING_AGAIN: Duration = Duration::from_secs(1);
/// How long Windows may keep file and folder details before asking again.
const INFO_TIMEOUT_MS: u32 = 1000;
const SECTOR: u64 = 4096;

// fsctl.h

#[repr(C)]
struct VolumeParams {
    version: u16,
    sector_size: u16,
    sectors_per_allocation_unit: u16,
    max_component_length: u16,
    volume_creation_time: u64,
    volume_serial_number: u32,
    transact_timeout: u32,
    irp_timeout: u32,
    irp_capacity: u32,
    file_info_timeout: u32,
    flags: u32,
    prefix: [u16; 192],
    file_system_name: [u16; 16],
    flags_v1: u32,
    volume_info_timeout: u32,
    dir_info_timeout: u32,
    security_timeout: u32,
    stream_info_timeout: u32,
    ea_timeout: u32,
    fsext_control_code: u32,
    reserved32: [u32; 1],
    reserved64: [u64; 2],
}
const _: () = assert!(size_of::<VolumeParams>() == 504);

// Bits of `VolumeParams::flags`.
const CASE_PRESERVED_NAMES: u32 = 1 << 1;
const UNICODE_ON_DISK: u32 = 1 << 2;
const PERSISTENT_ACLS: u32 = 1 << 3;
const POST_CLEANUP_WHEN_MODIFIED_ONLY: u32 = 1 << 10;
const FLUSH_AND_PURGE_ON_CLEANUP: u32 = 1 << 14;
const UM_FILE_CONTEXT_IS_USER_CONTEXT2: u32 = 1 << 16;
// Of `VolumeParams::flags_v1`.
const DIR_INFO_TIMEOUT_VALID: u32 = 1 << 1;

#[repr(C)]
struct VolumeInfo {
    total_size: u64,
    free_size: u64,
    volume_label_length: u16,
    volume_label: [u16; 32],
}
const _: () = assert!(size_of::<VolumeInfo>() == 88);

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct FileInfo {
    file_attributes: u32,
    reparse_tag: u32,
    allocation_size: u64,
    file_size: u64,
    creation_time: u64,
    last_access_time: u64,
    last_write_time: u64,
    change_time: u64,
    index_number: u64,
    hard_links: u32,
    ea_size: u32,
}
const _: () = assert!(size_of::<FileInfo>() == 72);

/// `FSP_FSCTL_DIR_INFO` with room for the longest name.
#[repr(C)]
struct DirInfo {
    size: u16,
    file_info: FileInfo,
    next_offset: [u8; 24],
    name: [u16; 256],
}
const DIR_INFO_HEAD: usize = 104;
const _: () = assert!(std::mem::offset_of!(DirInfo, name) == DIR_INFO_HEAD);

// winfsp.h

/// The start of `FSP_FILE_SYSTEM`: all we touch of it.
#[repr(C)]
struct FileSystemHead {
    version: u16,
    user_context: *mut c_void,
}

/// `FSP_FILE_SYSTEM_INTERFACE`: 64 operations, unset ones null.
#[repr(C)]
struct Interface([*const c_void; 64]);

const GET_VOLUME_INFO: usize = 0;
const GET_SECURITY_BY_NAME: usize = 2;
const CREATE: usize = 3;
const OPEN: usize = 4;
const OVERWRITE: usize = 5;
const CLEANUP: usize = 6;
const CLOSE: usize = 7;
const READ: usize = 8;
const WRITE: usize = 9;
const FLUSH: usize = 10;
const GET_FILE_INFO: usize = 11;
const SET_BASIC_INFO: usize = 12;
const SET_FILE_SIZE: usize = 13;
const CAN_DELETE: usize = 14;
const RENAME: usize = 15;
const GET_SECURITY: usize = 16;
const SET_SECURITY: usize = 17;
const READ_DIRECTORY: usize = 18;

type Fs = *mut c_void;
type Ctx = *mut c_void;
type Wstr = *const u16;

struct Api {
    create: unsafe extern "C" fn(Wstr, *const VolumeParams, *const Interface, *mut Fs) -> NtStatus,
    delete: unsafe extern "C" fn(Fs),
    set_mount_point: unsafe extern "C" fn(Fs, Wstr) -> NtStatus,
    remove_mount_point: unsafe extern "C" fn(Fs),
    start_dispatcher: unsafe extern "C" fn(Fs, u32) -> NtStatus,
    stop_dispatcher: unsafe extern "C" fn(Fs),
    mount_point: unsafe extern "C" fn(Fs) -> Wstr,
    add_dir_info: unsafe extern "C" fn(*mut DirInfo, *mut c_void, u32, *mut u32) -> u8,
}

// SAFETY: plain function pointers into a DLL that stays loaded.
unsafe impl Send for Api {}
unsafe impl Sync for Api {}

fn api() -> Result<&'static Api> {
    static API: OnceLock<std::result::Result<Api, String>> = OnceLock::new();
    API.get_or_init(load)
        .as_ref()
        .map_err(|e| if e.is_empty() { PlatformError::NotInstalled("WinFsp") } else { PlatformError::Os(e.clone()) })
}

/// Loads WinFsp's DLL: from the DLL search path, or from where its
/// installer put it. An empty error means it isn't installed.
fn load() -> std::result::Result<Api, String> {
    let module = match unsafe { LoadLibraryW(PCWSTR(wide(DLL).as_ptr())) } {
        Ok(m) => m,
        Err(_) => {
            let mut dir = [0u16; 260];
            let mut size = size_of_val(&dir) as u32;
            let found = unsafe {
                RegGetValueW(
                    HKEY_LOCAL_MACHINE,
                    PCWSTR(wide("SOFTWARE\\WOW6432Node\\WinFsp").as_ptr()),
                    PCWSTR(wide("InstallDir").as_ptr()),
                    RRF_RT_REG_SZ,
                    None,
                    Some(dir.as_mut_ptr().cast()),
                    Some(&mut size),
                )
            };
            if found.is_err() {
                return Err(String::new());
            }
            let dir = String::from_utf16_lossy(&dir[..(size as usize / 2).saturating_sub(1)]);
            let path = Path::new(&dir).join("bin").join(DLL);
            unsafe { LoadLibraryW(PCWSTR(wide(&path.to_string_lossy()).as_ptr())) }
                .map_err(|e| format!("loading {}: {e}", path.display()))?
        }
    };
    let get = |name: &str| -> std::result::Result<*const c_void, String> {
        let cname = format!("{name}\0");
        unsafe { GetProcAddress(module, PCSTR(cname.as_ptr())) }
            .map(|f| f as *const c_void)
            .ok_or_else(|| format!("{DLL} has no {name}; update WinFsp"))
    };
    /// An export as the function type of the field it goes in.
    unsafe fn as_fn<F: Copy>(p: *const c_void) -> F {
        const { assert!(size_of::<F>() == size_of::<*const c_void>()) };
        // SAFETY: the caller names the export's real C signature.
        unsafe { std::mem::transmute_copy(&p) }
    }
    // SAFETY: each pointer is the export of that name, whose C signature
    // the field's type repeats.
    unsafe {
        Ok(Api {
            create: as_fn(get("FspFileSystemCreate")?),
            delete: as_fn(get("FspFileSystemDelete")?),
            set_mount_point: as_fn(get("FspFileSystemSetMountPoint")?),
            remove_mount_point: as_fn(get("FspFileSystemRemoveMountPoint")?),
            start_dispatcher: as_fn(get("FspFileSystemStartDispatcher")?),
            stop_dispatcher: as_fn(get("FspFileSystemStopDispatcher")?),
            mount_point: as_fn(get("FspFileSystemMountPointF")?),
            add_dir_info: as_fn(get("FspFileSystemAddDirInfo")?),
        })
    }
}

pub(crate) struct WinFspMounter;

impl DriveMounter for WinFspMounter {
    fn mount(&self, label: &str, source: Arc<dyn DriveSource>) -> Result<Box<dyn MountedDrive>> {
        static OLD_ONES: std::sync::Once = std::sync::Once::new();
        OLD_ONES.call_once(close_stand_ins);
        let api = api()?;
        let volume = Volume::new(label, source)?;
        // Known before the drive shows, so Explorer's first look has it.
        let got = Space::fetch(&*volume.source);
        volume.space.lock().unwrap_or_else(|e| e.into_inner()).set(got);
        let volume = Box::into_raw(Box::new(volume));
        let mut params: VolumeParams = unsafe { std::mem::zeroed() };
        params.version = size_of::<VolumeParams>() as u16;
        params.sector_size = SECTOR as u16;
        params.sectors_per_allocation_unit = 1;
        params.max_component_length = 255;
        params.volume_creation_time = filetime(SystemTime::now());
        params.volume_serial_number =
            label.bytes().fold(0x811C_9DC5u32, |h, b| (h ^ u32::from(b)).wrapping_mul(16_777_619));
        params.file_info_timeout = INFO_TIMEOUT_MS;
        // Windows keeps no listings: it would give what a link leads to
        // also to those who opened the link itself. See `Open::link_itself`.
        params.dir_info_timeout = 0;
        params.flags_v1 = DIR_INFO_TIMEOUT_VALID;
        params.flags = CASE_PRESERVED_NAMES
            | UNICODE_ON_DISK
            | PERSISTENT_ACLS
            | POST_CLEANUP_WHEN_MODIFIED_ONLY
            | FLUSH_AND_PURGE_ON_CLEANUP
            | UM_FILE_CONTEXT_IS_USER_CONTEXT2;
        for (slot, c) in params.file_system_name.iter_mut().zip(FS_NAME.encode_utf16()) {
            *slot = c;
        }

        let mut fs: Fs = std::ptr::null_mut();
        let device = wide("WinFsp.Disk");
        let folder = mount_folder(label);
        // SAFETY: the parameters and interface outlive the call (WinFsp
        // copies what it keeps of them), and `volume` lives until the drive
        // is dropped, after the dispatcher stopped.
        unsafe {
            let status = (api.create)(device.as_ptr(), &params, interface(), &mut fs);
            if status != STATUS_SUCCESS {
                drop(Box::from_raw(volume));
                if let Some(folder) = &folder {
                    stand_in_if_listed(folder);
                }
                return Err(status_error("making the drive", status));
            }
            (*fs.cast::<FileSystemHead>()).user_context = volume.cast();
            let mut drive = WinFspDrive { api, fs, volume, folder: None };
            // In a folder of its own, which Explorer shows next to This PC;
            // as a drive of This PC (Z:, counting down) if that can't be.
            let in_folder = folder.filter(|f| {
                let status = (api.set_mount_point)(fs, wide(&f.to_string_lossy()).as_ptr());
                if status != STATUS_SUCCESS {
                    eprintln!("otherdesk: {} as a drive instead", status_error("mounting in a folder", status));
                    stand_in_if_listed(f);
                }
                status == STATUS_SUCCESS
            });
            if in_folder.is_none() {
                let status = (api.set_mount_point)(fs, std::ptr::null());
                if status != STATUS_SUCCESS {
                    return Err(status_error("giving the drive a letter", status));
                }
            }
            drive.folder = in_folder;
            let status = (api.start_dispatcher)(fs, 0);
            if status != STATUS_SUCCESS {
                return Err(status_error("starting the drive", status));
            }
            // Next to This PC, for as long as the computer is paired.
            if let Some(folder) = &drive.folder {
                let key = folder_key(folder);
                sidebar::add(&key, &key, &format!("{}\\", folder.to_string_lossy()));
            }
            Ok(Box::new(drive))
        }
    }

    fn show(&self, path: &str) -> Result<()> {
        let folder = format!("{}\\", path.trim_end_matches('\\'));
        // Through its entry next to This PC, where it has one.
        let key = Path::new(path.trim_end_matches('\\'));
        let in_computers = computers_folder().is_some_and(|base| key.parent().is_some_and(|p| same_path(p, &base)));
        let key = folder_key(key);
        let target = if in_computers && sidebar::has(&key) { sidebar::shell_path(&key) } else { folder };
        std::process::Command::new("explorer.exe")
            .arg(target)
            .spawn()
            .map(|_| ())
            .map_err(|e| PlatformError::Os(format!("opening Explorer: {e}")))
    }

    fn forget(&self, label: &str) {
        let Some(base) = computers_folder() else { return };
        for folder in folders_for(&base, label) {
            let key = folder_key(&folder);
            if sidebar::has(&key) {
                sidebar::remove(&key);
            }
            // The empty folder that stood in for it; never one showing a
            // computer now.
            if !shows_other_computer(&folder) {
                let _ = std::fs::remove_dir(&folder);
            }
        }
    }
}

fn status_error(doing: &str, status: NtStatus) -> PlatformError {
    PlatformError::Os(format!("{doing}: WinFsp error 0x{:08X}", status as u32))
}

fn interface() -> &'static Interface {
    struct Shared(Interface);
    // SAFETY: function pointers, never changed.
    unsafe impl Sync for Shared {}
    unsafe impl Send for Shared {}
    static INTERFACE: OnceLock<Shared> = OnceLock::new();
    &INTERFACE
        .get_or_init(|| {
            let mut slots = [std::ptr::null::<c_void>(); 64];
            slots[GET_VOLUME_INFO] = get_volume_info as *const c_void;
            slots[GET_SECURITY_BY_NAME] = get_security_by_name as *const c_void;
            slots[CREATE] = create as *const c_void;
            slots[OPEN] = open as *const c_void;
            slots[OVERWRITE] = overwrite as *const c_void;
            slots[CLEANUP] = cleanup as *const c_void;
            slots[CLOSE] = close as *const c_void;
            slots[READ] = read as *const c_void;
            slots[WRITE] = write as *const c_void;
            slots[FLUSH] = flush as *const c_void;
            slots[GET_FILE_INFO] = get_file_info as *const c_void;
            slots[SET_BASIC_INFO] = set_basic_info as *const c_void;
            slots[SET_FILE_SIZE] = set_file_size as *const c_void;
            slots[CAN_DELETE] = can_delete as *const c_void;
            slots[RENAME] = rename as *const c_void;
            slots[GET_SECURITY] = get_security as *const c_void;
            slots[SET_SECURITY] = set_security as *const c_void;
            slots[READ_DIRECTORY] = read_directory as *const c_void;
            Shared(Interface(slots))
        })
        .0
}

struct WinFspDrive {
    api: &'static Api,
    fs: Fs,
    volume: *mut Volume,
    /// The folder it is shown in, when not a drive letter.
    folder: Option<PathBuf>,
}

// SAFETY: WinFsp's file system object may be stopped and deleted from any
// thread; `Volume` is Sync.
unsafe impl Send for WinFspDrive {}

impl MountedDrive for WinFspDrive {
    fn path(&self) -> String {
        // SAFETY: the file system is alive while we are.
        unsafe { from_wide((self.api.mount_point)(self.fs)) }
    }
}

impl Drop for WinFspDrive {
    fn drop(&mut self) {
        // SAFETY: the letter goes first so nothing new starts, then the
        // dispatcher (waiting for operations under way), then the rest;
        // only then is nothing left that uses the volume.
        unsafe {
            // Those operations fail now rather than when the other computer
            // answers, if it still does.
            (*self.volume).source.close();
            (self.api.remove_mount_point)(self.fs);
            // At once, so nobody makes an ordinary folder there meanwhile.
            let stands_in = self.folder.as_deref().is_some_and(stand_in_if_listed);
            (self.api.stop_dispatcher)(self.fs);
            (self.api.delete)(self.fs);
            drop(Box::from_raw(self.volume));
            if stands_in {
                return;
            }
        }
        if let Some(folder) = &self.folder {
            // WinFsp takes its own away itself; in case it hadn't yet.
            let _ = std::fs::remove_dir(folder);
            stand_in_if_listed(folder);
        }
    }
}

/// What folders held when they were listed lately.
#[derive(Default)]
struct Listings {
    /// By path in lower case.
    known: HashMap<String, Listing>,
    /// Listings asked for and not answered yet, by number: the folder, and
    /// whether something in it changed since. The answer may then be from
    /// before the change, and isn't kept.
    asked: HashMap<u64, (String, bool)>,
    next: u64,
}

impl Listings {
    fn ask(&mut self, path: &str) -> u64 {
        self.next += 1;
        self.asked.insert(self.next, (path.to_lowercase(), false));
        self.next
    }

    /// The answer to `ask`, or `None` when it failed.
    fn answered(&mut self, number: u64, entries: Option<&[FsInfo]>) {
        let Some((path, changed)) = self.asked.remove(&number) else { return };
        let Some(entries) = entries.filter(|_| !changed) else { return };
        let by_name = entries.iter().enumerate().map(|(i, e)| (e.name.to_lowercase(), i)).collect();
        self.known.retain(|_, l| l.at.elapsed() < LISTING_FRESH);
        self.known.insert(path, Listing { at: Instant::now(), entries: entries.to_vec(), by_name });
    }

    fn get(&self, path: &str, fresh: Duration) -> Option<&Listing> {
        self.known.get(&path.to_lowercase()).filter(|l| l.at.elapsed() < fresh)
    }

    /// Something at `path` changes: listings of the folder it is in, and of
    /// it and what is in it when it is a folder, are out of date.
    fn forget(&mut self, path: &str) {
        let path = path.to_lowercase();
        let parent = split(&path).0;
        let about =
            |p: &str| p == parent || p.strip_prefix(&path).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
        self.known.retain(|p, _| !about(p));
        for (p, changed) in self.asked.values_mut() {
            *changed |= about(p);
        }
    }
}

struct Listing {
    at: Instant,
    entries: Vec<FsInfo>,
    /// Which of `entries` has a name, in lower case.
    by_name: HashMap<String, usize>,
}

/// One mounted drive: where its files come from, and what we remember.
struct Volume {
    /// Where everything that is open is, by its context: what one of them
    /// renames, the others have open too, or something in it.
    paths: Mutex<HashMap<usize, Arc<Mutex<String>>>>,
    source: Arc<dyn DriveSource>,
    label: Vec<u16>,
    /// Every file and folder's security descriptor: whoever is signed in
    /// here may do anything, with elevated programs too, and nobody else
    /// using this computer; the other computer decides what really happens.
    security: Vec<u8>,
    listings: Mutex<Listings>,
    /// Size and free space, refreshed in the background: see
    /// [`get_volume_info`].
    space: Arc<Mutex<Space>>,
    /// The other computer's drives (the folders of the top level) as last
    /// seen, by lowercased name.
    drives: Mutex<HashMap<String, FsInfo>>,
}

#[derive(Default)]
struct Space {
    at: Option<Instant>,
    total: u64,
    free: u64,
    refreshing: bool,
}

impl Space {
    fn fetch(source: &dyn DriveSource) -> Option<(u64, u64)> {
        match source.call(FsOp::Space, &[]) {
            Ok((FsOk::Space { total, free }, _)) => Some((total, free)),
            _ => None,
        }
    }

    fn set(&mut self, got: Option<(u64, u64)>) {
        self.at = Some(Instant::now());
        self.refreshing = false;
        if let Some((total, free)) = got {
            (self.total, self.free) = (total, free);
        }
    }
}

impl Volume {
    fn new(label: &str, source: Arc<dyn DriveSource>) -> Result<Self> {
        let mut label: Vec<u16> = label.encode_utf16().collect();
        label.truncate(32);
        Ok(Volume {
            paths: Mutex::default(),
            source,
            label,
            security: security_descriptor(&only_for(&current_user()?))?,
            listings: Mutex::default(),
            space: Arc::default(),
            drives: Mutex::new(HashMap::new()),
        })
    }

    fn call(&self, op: FsOp, data: &[u8]) -> std::result::Result<(FsOk, Vec<u8>), FsError> {
        self.source.call(op, data)
    }

    fn info(&self, op: FsOp) -> std::result::Result<FsInfo, FsError> {
        match self.call(op, &[])? {
            (FsOk::Info(info), _) => Ok(info),
            _ => Err(unexpected()),
        }
    }

    fn done(&self, op: FsOp) -> std::result::Result<(), FsError> {
        match self.call(op, &[])? {
            (FsOk::Done, _) => Ok(()),
            _ => Err(unexpected()),
        }
    }

    fn listings(&self) -> MutexGuard<'_, Listings> {
        self.listings.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn stat(&self, path: &str) -> std::result::Result<FsInfo, FsError> {
        if path.is_empty() {
            return Ok(FsInfo {
                name: String::new(),
                dir: true,
                size: 0,
                attributes: FILE_ATTRIBUTE_DIRECTORY,
                created: 0,
                accessed: 0,
                modified: 0,
                label: None,
            });
        }
        if let Some(drive) = self.drive_of_ini(path) {
            return Ok(disk_ini_info(&drive));
        }
        let (parent, name) = split(path);
        if let Some(known) = self.listings().get(parent, LISTING_FRESH) {
            return known.by_name.get(&name.to_lowercase()).map(|&i| known.entries[i].clone()).ok_or(FsError::NotFound);
        }
        let info = self.info(FsOp::Stat { path: path.to_owned() })?;
        if depth(path) == 1 {
            let info = as_drive(info);
            self.drives().insert(info.name.to_lowercase(), info.clone());
            return Ok(info);
        }
        Ok(info)
    }

    fn list(&self, path: &str) -> std::result::Result<Vec<FsInfo>, FsError> {
        let number = self.listings().ask(path);
        let entries = self.ask_list(path);
        self.listings().answered(number, entries.as_deref().ok());
        entries
    }

    fn ask_list(&self, path: &str) -> std::result::Result<Vec<FsInfo>, FsError> {
        let mut entries = match self.call(FsOp::List { path: path.to_owned() }, &[])? {
            (FsOk::List(entries), _) => entries,
            _ => return Err(unexpected()),
        };
        if path.is_empty() {
            entries = entries.into_iter().map(as_drive).collect();
            *self.drives() = entries.iter().map(|e| (e.name.to_lowercase(), e.clone())).collect();
        } else if depth(path) == 1
            && let Some(drive) = self.drive(path)
        {
            // Ours, in place of one the drive may have of its own.
            entries.retain(|e| !e.name.eq_ignore_ascii_case(DESKTOP_INI));
            entries.push(disk_ini_info(&drive));
        }
        Ok(entries)
    }

    /// [`Volume::list`], or the same as a moment ago.
    fn list_again(&self, path: &str) -> std::result::Result<Vec<FsInfo>, FsError> {
        if let Some(known) = self.listings().get(path, LISTING_AGAIN) {
            return Ok(known.entries.clone());
        }
        self.list(path)
    }

    fn drives(&self) -> MutexGuard<'_, HashMap<String, FsInfo>> {
        self.drives.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The other computer's drive called `name`.
    fn drive(&self, name: &str) -> Option<FsInfo> {
        if let Some(drive) = self.drives().get(&name.to_lowercase()) {
            return Some(drive.clone());
        }
        self.stat(name).ok().filter(|d| d.dir)
    }

    /// The drive whose `desktop.ini` `path` is, if it is one: the one we
    /// make, which gives the drive's folder a drive's icon and name.
    fn drive_of_ini(&self, path: &str) -> Option<FsInfo> {
        let (drive, name) = split(path);
        (depth(path) == 2 && name.eq_ignore_ascii_case(DESKTOP_INI)).then(|| self.drive(drive)).flatten()
    }

    fn paths(&self) -> MutexGuard<'_, HashMap<usize, Arc<Mutex<String>>>> {
        self.paths.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Hands `open` to WinFsp, until it closes it.
    fn opened(&self, open: Open) -> Ctx {
        let path = open.path.clone();
        let ctx: Ctx = Box::into_raw(Box::new(open)).cast();
        self.paths().insert(ctx.addr(), path);
        ctx
    }

    /// `from` is called `to` now, for everyone who has it open, or something
    /// in it.
    fn renamed(&self, from: &str, to: &str) {
        for path in self.paths().values() {
            let mut path = path.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(rest) = within(&path, from) {
                *path = format!("{to}{rest}");
            }
        }
    }

    /// Changes something at `path` with `change`. What we remember of it is
    /// out of date from before, for those who look meanwhile, until after:
    /// they may have been told how it was. Even when it fails: it may have
    /// changed all the same.
    fn changing<T>(&self, path: &str, change: impl FnOnce() -> T) -> T {
        self.listings().forget(path);
        let changed = change();
        self.listings().forget(path);
        changed
    }
}

fn unexpected() -> FsError {
    FsError::Other("the other computer answered something unexpected".into())
}

/// An open file or folder.
struct Open {
    /// Where it is now: see [`Volume::renamed`].
    path: Arc<Mutex<String>>,
    dir: bool,
    /// A link to a folder, opened to look at the link rather than at what it
    /// leads to: there is nothing in it. Whoever deletes a folder opens what
    /// is in it this way, and deletes whatever each lists.
    link_itself: bool,
    write: bool,
    /// The other computer's handle, opened the first time the contents are
    /// needed: Explorer opens many files only to look at their details.
    remote: Mutex<Option<u64>>,
    /// The folder's entries as last listed, for reading it in parts.
    listing: Mutex<Vec<FsInfo>>,
    /// What the file holds, when it is one we make rather than the other
    /// computer's: it can't be changed.
    made_here: Option<Vec<u8>>,
    /// The path the other computer was last asked whether it can delete.
    asked: Mutex<Option<String>>,
}

impl Open {
    fn path(&self) -> String {
        self.path.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn handle(&self, volume: &Volume) -> std::result::Result<u64, FsError> {
        if self.made_here.is_some() {
            return Err(FsError::Denied);
        }
        let mut remote = self.remote.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(h) = *remote {
            return Ok(h);
        }
        loop {
            let path = self.path();
            let open = |write| volume.call(FsOp::Open { path: path.clone(), write, create: false }, &[]);
            // A read-only or busy file can often still be read: then only
            // writing to it fails.
            let opened = match open(self.write) {
                Err(FsError::Denied | FsError::InUse) if self.write => open(false),
                other => other,
            };
            // Renamed meanwhile: that may have been another file, or none.
            let moved = self.path() != path;
            match opened {
                Ok((FsOk::Opened { handle, .. }, _)) if !moved => {
                    *remote = Some(handle);
                    return Ok(handle);
                }
                Ok((FsOk::Opened { handle, .. }, _)) => drop(volume.done(FsOp::Close { handle })),
                Err(e) if !moved => return Err(e),
                Err(_) => {}
                Ok(_) => return Err(unexpected()),
            }
        }
    }

    /// Where it is, as Windows tells an operation, or as we know it.
    fn path_as(&self, name: Wstr) -> String {
        if name.is_null() { self.path() } else { wire_path(name) }
    }

    /// Asks the other computer whether it can delete this, at `path`, by a
    /// rename to its own name: one that does nothing, but fails if deleting
    /// would. Asking also tells it that links show as links here, so that
    /// deleting something in one is meant.
    fn ask_to_delete(&self, volume: &Volume, path: &str) -> std::result::Result<(), FsError> {
        volume.done(FsOp::Rename { from: path.to_owned(), to: path.to_owned(), replace: false })?;
        *self.asked.lock().unwrap_or_else(|e| e.into_inner()) = Some(path.to_owned());
        Ok(())
    }

    fn close_remote(&self, volume: &Volume) {
        if let Some(handle) = self.remote.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = volume.done(FsOp::Close { handle });
        }
    }
}

// The operations. Each runs on one of WinFsp's dispatcher threads.

/// The volume a callback is for.
///
/// # Safety
/// `fs` is one of our file systems, whose user context is its `Volume`.
unsafe fn volume<'a>(fs: Fs) -> &'a Volume {
    unsafe { &*(*fs.cast::<FileSystemHead>()).user_context.cast::<Volume>() }
}

/// # Safety
/// `ctx` came from `create` or `open` and isn't closed yet.
unsafe fn opened<'a>(ctx: Ctx) -> &'a Open {
    unsafe { &*ctx.cast::<Open>() }
}

/// Runs an operation, turning its error, or a panic, into a status:
/// unwinding into WinFsp would abort the app.
fn guard(f: impl FnOnce() -> std::result::Result<(), FsError>) -> NtStatus {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(Ok(())) => STATUS_SUCCESS,
        Ok(Err(e)) => status_of(&e),
        Err(_) => STATUS_UNEXPECTED_IO_ERROR,
    }
}

fn status_of(e: &FsError) -> NtStatus {
    match e {
        FsError::NotFound => STATUS_OBJECT_NAME_NOT_FOUND,
        FsError::Exists => STATUS_OBJECT_NAME_COLLISION,
        FsError::Denied => STATUS_ACCESS_DENIED,
        FsError::NotEmpty => STATUS_DIRECTORY_NOT_EMPTY,
        FsError::InUse => STATUS_SHARING_VIOLATION,
        FsError::NotADirectory => STATUS_NOT_A_DIRECTORY,
        FsError::IsADirectory => STATUS_FILE_IS_A_DIRECTORY,
        FsError::Full => STATUS_DISK_FULL,
        FsError::Other(_) => STATUS_UNEXPECTED_IO_ERROR,
    }
}

/// Fails with this status, for the few that aren't an [`FsError`].
struct Status(NtStatus);

fn guard_status(f: impl FnOnce() -> std::result::Result<(), Status>) -> NtStatus {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(Ok(())) => STATUS_SUCCESS,
        Ok(Err(Status(s))) => s,
        Err(_) => STATUS_UNEXPECTED_IO_ERROR,
    }
}

impl From<FsError> for Status {
    fn from(e: FsError) -> Self {
        Status(status_of(&e))
    }
}

/// Answers from memory, never waiting for the other computer: to tell its
/// own drives from ours, it asks Windows about every drive it has, ours too,
/// which lands here. Waiting for it then would wait for ourselves.
unsafe extern "C" fn get_volume_info(fs: Fs, info: *mut VolumeInfo) -> NtStatus {
    guard(|| {
        let v = unsafe { volume(fs) };
        let (total, free) = {
            let mut space = v.space.lock().unwrap_or_else(|e| e.into_inner());
            let stale = space.at.is_none_or(|at| at.elapsed() >= Duration::from_secs(10));
            if stale && !space.refreshing {
                space.refreshing = true;
                let (source, space) = (v.source.clone(), v.space.clone());
                std::thread::spawn(move || {
                    let got = Space::fetch(&*source);
                    space.lock().unwrap_or_else(|e| e.into_inner()).set(got);
                });
            }
            (space.total, space.free)
        };
        let info = unsafe { &mut *info };
        info.total_size = total;
        info.free_size = free;
        info.volume_label = [0; 32];
        info.volume_label[..v.label.len()].copy_from_slice(&v.label);
        info.volume_label_length = (v.label.len() * 2) as u16;
        Ok(())
    })
}

unsafe extern "C" fn get_security_by_name(
    fs: Fs,
    name: Wstr,
    attributes: *mut u32,
    descriptor: *mut c_void,
    descriptor_size: *mut usize,
) -> NtStatus {
    guard_status(|| {
        let v = unsafe { volume(fs) };
        let info = v.stat(&wire_path(name))?;
        if !attributes.is_null() {
            // Not that it is a link: WinFsp would want to know where to. The
            // other computer follows it.
            unsafe { *attributes = file_info(&info).file_attributes & !FILE_ATTRIBUTE_REPARSE_POINT };
        }
        unsafe { copy_security(v, descriptor, descriptor_size) }
    })
}

/// # Safety
/// `descriptor` has room for `*descriptor_size` bytes; either may be null.
unsafe fn copy_security(
    v: &Volume,
    descriptor: *mut c_void,
    descriptor_size: *mut usize,
) -> std::result::Result<(), Status> {
    if descriptor_size.is_null() {
        return Ok(());
    }
    let room = unsafe { *descriptor_size };
    unsafe { *descriptor_size = v.security.len() };
    if room < v.security.len() {
        return Err(Status(STATUS_BUFFER_OVERFLOW));
    }
    if !descriptor.is_null() {
        unsafe { std::ptr::copy_nonoverlapping(v.security.as_ptr(), descriptor.cast(), v.security.len()) };
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
unsafe extern "C" fn create(
    fs: Fs,
    name: Wstr,
    options: u32,
    _granted: u32,
    attributes: u32,
    _descriptor: *mut c_void,
    _allocation: u64,
    ctx: *mut Ctx,
    out: *mut FileInfo,
) -> NtStatus {
    guard(|| {
        let v = unsafe { volume(fs) };
        let path = wire_path(name);
        if depth(&path) < 2 {
            // Drives can't be made from here.
            return Err(FsError::Denied);
        }
        if v.drive_of_ini(&path).is_some() {
            return Err(FsError::Exists);
        }
        let dir = options & FILE_DIRECTORY_FILE != 0;
        let (mut info, handle) = v.changing(&path, || {
            if dir {
                return Ok((v.info(FsOp::MakeDir { path: path.clone() })?, None));
            }
            match v.call(FsOp::Open { path: path.clone(), write: true, create: true }, &[])? {
                (FsOk::Opened { handle, info }, _) => Ok((info, Some(handle))),
                _ => Err(unexpected()),
            }
        })?;
        let extra = attributes & (FILE_ATTRIBUTE_READONLY | FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM);
        if extra != 0 {
            let set = FsOp::SetInfo {
                path: path.clone(),
                attributes: Some(attributes & !FILE_ATTRIBUTE_DIRECTORY),
                created: None,
                accessed: None,
                modified: None,
            };
            if let Ok(i) = v.changing(&path, || v.info(set)) {
                info = i;
            }
        }
        let open = Open {
            path: Arc::new(Mutex::new(path)),
            dir,
            link_itself: false,
            write: true,
            remote: Mutex::new(handle),
            listing: Mutex::new(Vec::new()),
            made_here: None,
            asked: Mutex::new(None),
        };
        unsafe {
            *ctx = v.opened(open);
            *out = file_info(&info);
        }
        Ok(())
    })
}

unsafe extern "C" fn open(
    fs: Fs,
    name: Wstr,
    options: u32,
    granted: u32,
    ctx: *mut Ctx,
    out: *mut FileInfo,
) -> NtStatus {
    guard(|| {
        let v = unsafe { volume(fs) };
        let path = wire_path(name);
        let info = v.stat(&path)?;
        if options & FILE_DIRECTORY_FILE != 0 && !info.dir {
            return Err(FsError::NotADirectory);
        }
        if options & FILE_NON_DIRECTORY_FILE != 0 && info.dir {
            return Err(FsError::IsADirectory);
        }
        let made_here = v.drive_of_ini(&path).map(|drive| disk_ini(&drive));
        let open = Open {
            path: Arc::new(Mutex::new(path)),
            dir: info.dir,
            link_itself: is_link(&info) && options & FILE_OPEN_REPARSE_POINT != 0,
            write: made_here.is_none() && granted & (FILE_WRITE_DATA | FILE_APPEND_DATA) != 0,
            remote: Mutex::new(None),
            listing: Mutex::new(Vec::new()),
            made_here,
            asked: Mutex::new(None),
        };
        unsafe {
            *ctx = v.opened(open);
            *out = file_info(&info);
        }
        Ok(())
    })
}

unsafe extern "C" fn overwrite(
    fs: Fs,
    ctx: Ctx,
    attributes: u32,
    replace: u8,
    _allocation: u64,
    out: *mut FileInfo,
) -> NtStatus {
    guard(|| {
        let (v, o) = unsafe { (volume(fs), opened(ctx)) };
        let handle = o.handle(v)?;
        let mut info = v.changing(&o.path(), || v.info(FsOp::SetSize { handle, size: 0 }))?;
        if replace != 0 || attributes & (FILE_ATTRIBUTE_READONLY | FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM) != 0 {
            let set = FsOp::SetInfo {
                path: o.path(),
                attributes: Some(if replace != 0 { attributes } else { info.attributes | attributes }),
                created: None,
                accessed: None,
                modified: None,
            };
            if let Ok(i) = v.changing(&o.path(), || v.info(set)) {
                info = i;
            }
        }
        unsafe { *out = file_info(&info) };
        Ok(())
    })
}

unsafe extern "C" fn cleanup(fs: Fs, ctx: Ctx, name: Wstr, flags: u32) {
    let _ = guard(|| {
        let (v, o) = unsafe { (volume(fs), opened(ctx)) };
        if flags & CLEANUP_DELETE != 0 {
            o.close_remote(v);
            let path = o.path_as(name);
            // A file made to go when it is closed was not asked about.
            if o.asked.lock().unwrap_or_else(|e| e.into_inner()).take().as_ref() != Some(&path) {
                let _ = o.ask_to_delete(v, &path);
            }
            // Windows has no way to report this failing, which is why it was
            // asked about. What failed all the same shows again: nothing here
            // remembers it as gone.
            let deleted = v.changing(&path, || v.done(FsOp::Delete { path: path.clone(), dir: o.dir }));
            if let Err(e) = deleted {
                eprintln!("otherdesk: could not delete something on the other computer: {e:?}");
            }
        }
        Ok(())
    });
}

unsafe extern "C" fn close(fs: Fs, ctx: Ctx) {
    let _ = guard(|| {
        let v = unsafe { volume(fs) };
        // SAFETY: WinFsp closes each context once, last.
        let o = unsafe { Box::from_raw(ctx.cast::<Open>()) };
        v.paths().remove(&ctx.addr());
        o.close_remote(v);
        Ok(())
    });
}

unsafe extern "C" fn read(fs: Fs, ctx: Ctx, buffer: *mut c_void, offset: u64, len: u32, done: *mut u32) -> NtStatus {
    guard_status(|| {
        let (v, o) = unsafe { (volume(fs), opened(ctx)) };
        if let Some(all) = &o.made_here {
            let from = usize::try_from(offset).unwrap_or(usize::MAX).min(all.len());
            let n = (all.len() - from).min(len as usize);
            if n == 0 && len > 0 {
                return Err(Status(STATUS_END_OF_FILE));
            }
            unsafe {
                std::ptr::copy_nonoverlapping(all[from..].as_ptr(), buffer.cast::<u8>(), n);
                *done = n as u32;
            }
            return Ok(());
        }
        let handle = o.handle(v)?;
        let data = match v.call(FsOp::Read { handle, offset, len }, &[])? {
            (FsOk::Data { .. }, data) => data,
            _ => return Err(unexpected().into()),
        };
        if data.is_empty() && len > 0 {
            return Err(Status(STATUS_END_OF_FILE));
        }
        let n = data.len().min(len as usize);
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), buffer.cast::<u8>(), n);
            *done = n as u32;
        }
        Ok(())
    })
}

#[allow(clippy::too_many_arguments)]
unsafe extern "C" fn write(
    fs: Fs,
    ctx: Ctx,
    buffer: *const c_void,
    offset: u64,
    len: u32,
    to_end: u8,
    constrained: u8,
    done: *mut u32,
    out: *mut FileInfo,
) -> NtStatus {
    guard(|| {
        let (v, o) = unsafe { (volume(fs), opened(ctx)) };
        let handle = o.handle(v)?;
        let data = unsafe { std::slice::from_raw_parts(buffer.cast::<u8>(), len as usize) };
        let op = FsOp::Write { handle, offset: (to_end == 0).then_some(offset), len, within: constrained != 0 };
        match v.changing(&o.path(), || v.call(op, data))? {
            (FsOk::Written { len, info }, _) => unsafe {
                *done = len;
                *out = file_info(&info);
            },
            _ => return Err(unexpected()),
        }
        Ok(())
    })
}

unsafe extern "C" fn flush(fs: Fs, ctx: Ctx, out: *mut FileInfo) -> NtStatus {
    guard(|| {
        if ctx.is_null() {
            // The whole drive: nothing kept here.
            return Ok(());
        }
        let (v, o) = unsafe { (volume(fs), opened(ctx)) };
        let handle = *o.remote.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(handle) = handle {
            v.done(FsOp::Flush { handle })?;
        }
        if !out.is_null() {
            let info = v.stat(&o.path())?;
            unsafe { *out = file_info(&info) };
        }
        Ok(())
    })
}

unsafe extern "C" fn get_file_info(fs: Fs, ctx: Ctx, out: *mut FileInfo) -> NtStatus {
    guard(|| {
        let (v, o) = unsafe { (volume(fs), opened(ctx)) };
        let info = v.stat(&o.path())?;
        unsafe { *out = file_info(&info) };
        Ok(())
    })
}

#[allow(clippy::too_many_arguments)]
unsafe extern "C" fn set_basic_info(
    fs: Fs,
    ctx: Ctx,
    attributes: u32,
    created: u64,
    accessed: u64,
    modified: u64,
    _changed: u64,
    out: *mut FileInfo,
) -> NtStatus {
    guard(|| {
        let (v, o) = unsafe { (volume(fs), opened(ctx)) };
        let path = o.path();
        if depth(&path) < 2 || o.made_here.is_some() {
            let info = v.stat(&path)?;
            unsafe { *out = file_info(&info) };
            return Ok(());
        }
        let some = |t: u64| (t != 0).then_some(t);
        let op = FsOp::SetInfo {
            path: path.clone(),
            attributes: (attributes != INVALID_FILE_ATTRIBUTES)
                .then_some(attributes & !(FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)),
            created: some(created),
            accessed: some(accessed),
            modified: some(modified),
        };
        let info = v.changing(&path, || v.info(op))?;
        unsafe { *out = file_info(&info) };
        Ok(())
    })
}

unsafe extern "C" fn set_file_size(fs: Fs, ctx: Ctx, size: u64, allocation: u8, out: *mut FileInfo) -> NtStatus {
    guard(|| {
        let (v, o) = unsafe { (volume(fs), opened(ctx)) };
        let path = o.path();
        let current = v.stat(&path)?;
        // Room set aside for a file only matters here when it is less
        // than what the file holds: then the file is cut short.
        let info = if allocation == 0 || size < current.size {
            let handle = o.handle(v)?;
            v.changing(&path, || v.info(FsOp::SetSize { handle, size }))?
        } else {
            current
        };
        unsafe { *out = file_info(&info) };
        Ok(())
    })
}

unsafe extern "C" fn can_delete(fs: Fs, ctx: Ctx, name: Wstr) -> NtStatus {
    guard(|| {
        let (v, o) = unsafe { (volume(fs), opened(ctx)) };
        let path = o.path_as(name);
        if depth(&path) < 2 || o.made_here.is_some() {
            return Err(FsError::Denied);
        }
        // What a link to a folder leads to stays, however much is in it.
        // Asked anew: a folder can be a link by now, or no longer.
        if o.dir && !is_link(&v.info(FsOp::Stat { path: path.clone() })?) && !v.list(&path)?.is_empty() {
            return Err(FsError::NotEmpty);
        }
        o.ask_to_delete(v, &path)
    })
}

unsafe extern "C" fn rename(fs: Fs, ctx: Ctx, name: Wstr, new_name: Wstr, replace: u8) -> NtStatus {
    guard(|| {
        let (v, o) = unsafe { (volume(fs), opened(ctx)) };
        let from = o.path_as(name);
        let to = wire_path(new_name);
        if depth(&from) < 2 || depth(&to) < 2 || o.made_here.is_some() || v.drive_of_ini(&to).is_some() {
            return Err(FsError::Denied);
        }
        let op = FsOp::Rename { from: from.clone(), to: to.clone(), replace: replace != 0 };
        v.changing(&from, || v.changing(&to, || v.done(op)))?;
        v.renamed(&from, &to);
        Ok(())
    })
}

unsafe extern "C" fn get_security(fs: Fs, _ctx: Ctx, descriptor: *mut c_void, descriptor_size: *mut usize) -> NtStatus {
    guard_status(|| unsafe { copy_security(volume(fs), descriptor, descriptor_size) })
}

unsafe extern "C" fn set_security(_fs: Fs, _ctx: Ctx, _what: u32, _descriptor: *mut c_void) -> NtStatus {
    // Permissions are the other computer's business; accept and move on.
    STATUS_SUCCESS
}

unsafe extern "C" fn read_directory(
    fs: Fs,
    ctx: Ctx,
    _pattern: Wstr,
    marker: Wstr,
    buffer: *mut c_void,
    len: u32,
    done: *mut u32,
) -> NtStatus {
    guard(|| {
        let (v, o) = unsafe { (volume(fs), opened(ctx)) };
        let api = api().map_err(|e| FsError::Other(e.to_string()))?;
        let path = o.path();
        let mut listing = o.listing.lock().unwrap_or_else(|e| e.into_inner());
        if marker.is_null() || listing.is_empty() {
            let mut entries = if o.link_itself { Vec::new() } else { v.list_again(&path)? };
            entries.sort_by_key(|e| e.name.to_lowercase());
            let mut all = Vec::with_capacity(entries.len() + 2);
            if !path.is_empty() {
                let here = v.stat(&path).unwrap_or_else(|_| v.stat("").expect("the top level"));
                all.push(FsInfo { name: ".".into(), ..here.clone() });
                all.push(FsInfo { name: "..".into(), ..here });
            }
            all.extend(entries);
            *listing = all;
        }
        // Go on after the entry named by the marker (the last one already
        // given); if it is gone, after where it would be.
        let start = if marker.is_null() {
            0
        } else {
            let marker = unsafe { from_wide(marker) };
            match listing.iter().position(|e| e.name.eq_ignore_ascii_case(&marker) || e.name == marker) {
                Some(i) => i + 1,
                None => {
                    let key = marker.to_lowercase();
                    listing
                        .iter()
                        .position(|e| e.name != "." && e.name != ".." && e.name.to_lowercase() > key)
                        .unwrap_or(listing.len())
                }
            }
        };
        unsafe { *done = 0 };
        for entry in &listing[start..] {
            let name: Vec<u16> = entry.name.encode_utf16().collect();
            if name.len() > 255 {
                continue;
            }
            let mut d = DirInfo {
                size: (DIR_INFO_HEAD + name.len() * 2) as u16,
                file_info: file_info(entry),
                next_offset: [0; 24],
                name: [0; 256],
            };
            d.name[..name.len()].copy_from_slice(&name);
            if unsafe { (api.add_dir_info)(&mut d, buffer, len, done) } == 0 {
                // The buffer is full: Windows asks again from here.
                return Ok(());
            }
        }
        unsafe { (api.add_dir_info)(std::ptr::null_mut(), buffer, len, done) };
        Ok(())
    })
}

// Helpers.

/// What makes a folder show as something else in Explorer.
const DESKTOP_INI: &str = "desktop.ini";

/// One of the other computer's drives, as a folder of the top level. The
/// top folder of a drive is hidden and a system one, which Explorer would
/// hide; read-only instead, which has it read the folder's desktop.ini.
fn as_drive(info: FsInfo) -> FsInfo {
    let shown = info.attributes & !(FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM | FILE_ATTRIBUTE_REPARSE_POINT);
    FsInfo { attributes: shown | FILE_ATTRIBUTE_READONLY | FILE_ATTRIBUTE_DIRECTORY, dir: true, ..info }
}

/// The desktop.ini a drive's folder gets: a drive's icon, and its name as
/// This PC would give it, like `OS (C:)`.
fn disk_ini(drive: &FsInfo) -> Vec<u8> {
    let letter = (drive.name.len() == 1 && drive.name.chars().all(|c| c.is_ascii_alphabetic()))
        .then(|| format!("{}:", drive.name.to_uppercase()));
    let name = match (&drive.label, letter) {
        (Some(label), Some(letter)) => format!("{label} ({letter})"),
        (None, Some(letter)) => format!("Disk ({letter})"),
        (Some(label), None) => label.clone(),
        (None, None) => drive.name.clone(),
    };
    let text = format!(
        "[.ShellClassInfo]\r\nIconResource=%SystemRoot%\\System32\\imageres.dll,-32\r\nLocalizedResourceName={name}\r\n"
    );
    // UTF-16 with its mark, so any name comes through.
    std::iter::once(0xFEFF).chain(text.encode_utf16()).flat_map(u16::to_le_bytes).collect()
}

fn disk_ini_info(drive: &FsInfo) -> FsInfo {
    FsInfo {
        name: DESKTOP_INI.into(),
        dir: false,
        size: disk_ini(drive).len() as u64,
        attributes: FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM | FILE_ATTRIBUTE_READONLY,
        created: drive.created,
        accessed: drive.accessed,
        modified: drive.modified,
        label: None,
    }
}

/// A link to a folder. Whoever deletes a folder must see that this is one,
/// or they would delete what it leads to first.
fn is_link(info: &FsInfo) -> bool {
    info.dir && info.attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

fn file_info(info: &FsInfo) -> FileInfo {
    // Links to files show as the files: deleting one only ever takes the
    // link, and programs that look at a link want to know where it leads,
    // which we can't tell.
    let mut attributes = info.attributes & !FILE_ATTRIBUTE_REPARSE_POINT;
    let mut reparse_tag = 0;
    if info.dir {
        attributes |= FILE_ATTRIBUTE_DIRECTORY;
        // On every way to it, opened through or not: Windows shares what we
        // say among everyone who has it open.
        if is_link(info) {
            attributes |= FILE_ATTRIBUTE_REPARSE_POINT;
            reparse_tag = IO_REPARSE_TAG_SYMLINK;
        }
    } else if attributes == 0 {
        attributes = FILE_ATTRIBUTE_NORMAL;
    }
    FileInfo {
        file_attributes: attributes,
        reparse_tag,
        allocation_size: info.size.div_ceil(SECTOR) * SECTOR,
        file_size: info.size,
        creation_time: info.created,
        last_access_time: info.accessed,
        last_write_time: info.modified,
        change_time: info.modified,
        ..FileInfo::default()
    }
}

/// WinFsp's `\C\Users` as the protocol's `C/Users`.
fn wire_path(name: Wstr) -> String {
    if name.is_null() {
        return String::new();
    }
    let name = unsafe { from_wide(name) };
    name.trim_matches('\\').replace('\\', "/")
}

/// How many folders deep `path` is: 0 for the top level, 1 for a drive.
fn depth(path: &str) -> usize {
    if path.is_empty() { 0 } else { path.split('/').count() }
}

/// What follows `folder` in `path` when that is it (nothing) or in it
/// (`/ana`), however their letters are written.
fn within<'a>(path: &'a str, folder: &str) -> Option<&'a str> {
    let mut end = 0;
    let mut parts = path.split('/');
    for name in folder.split('/') {
        let part = parts.next().filter(|part| part.to_lowercase() == name.to_lowercase())?;
        end += part.len() + 1;
    }
    Some(&path[end - 1..])
}

/// `C/Users/ana` → (`C/Users`, `ana`).
fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

pub(crate) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// # Safety
/// `p` is null or a NUL-terminated UTF-16 string.
unsafe fn from_wide(p: Wstr) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut len = 0;
    while unsafe { *p.add(len) } != 0 {
        len += 1;
    }
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, len) })
}

fn filetime(t: SystemTime) -> u64 {
    const FROM_1601: u64 = 116_444_736_000_000_000;
    t.duration_since(UNIX_EPOCH).map_or(0, |d| FROM_1601 + (d.as_nanos() / 100) as u64)
}

/// Full access for user `sid` and Windows itself. An elevated program of the
/// same person runs as the same user, so it is let in as well.
fn only_for(sid: &str) -> String {
    format!("O:{sid}G:{sid}D:P(A;;FA;;;SY)(A;;FA;;;{sid})")
}

/// The user this process runs as, as `S-1-5-21-…`.
fn current_user() -> Result<String> {
    let error = |e| PlatformError::Os(format!("finding who is signed in: {e}"));
    let mut token = HANDLE::default();
    // SAFETY: a buffer with room for any user's SID (TOKEN_USER and at most
    // 68 bytes) and aligned for it, and handles and strings freed once.
    unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).map_err(error)?;
        let mut buffer = [0u64; 32];
        let mut size = 0;
        let got = GetTokenInformation(
            token,
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            size_of_val(&buffer) as u32,
            &mut size,
        );
        let _ = CloseHandle(token);
        got.map_err(error)?;
        let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
        let mut text = PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut text).map_err(error)?;
        let sid = from_wide(text.0);
        let _ = LocalFree(Some(HLOCAL(text.0.cast())));
        Ok(sid)
    }
}

fn security_descriptor(sddl: &str) -> Result<Vec<u8>> {
    let mut sd = PSECURITY_DESCRIPTOR::default();
    let mut size = 0u32;
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(wide(sddl).as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            Some(&mut size),
        )
        .map_err(|e| PlatformError::Os(format!("making the drive's permissions: {e}")))?;
        let bytes = std::slice::from_raw_parts(sd.0.cast::<u8>(), size as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(sd.0)));
        Ok(bytes)
    }
}

// This computer's own drives, for other computers to open.

pub(crate) fn drive_letters() -> Vec<char> {
    let mask = unsafe { GetLogicalDrives() };
    (0..26u8).filter(|i| mask & (1 << i) != 0).map(|i| char::from(b'A' + i)).collect()
}

pub(crate) fn file_id(path: &Path) -> Option<(u32, u64)> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    let flags = FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT;
    let file = std::fs::OpenOptions::new().access_mode(0).custom_flags(flags.0).open(path).ok()?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: a handle we hold, and a structure to fill.
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }.ok()?;
    Some((info.dwVolumeSerialNumber, u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow)))
}

/// Whether the drive or mounted folder at `path` shows another computer. Not
/// a CD drive: asking one without a disc can take a while.
pub(crate) fn shows_other_computer(path: &Path) -> bool {
    let root = wide(&format!("{}\\", path.to_string_lossy().trim_end_matches('\\')));
    if unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) } == DRIVE_CDROM {
        return false;
    }
    let mut name = [0u16; 32];
    let ok = unsafe { GetVolumeInformationW(PCWSTR(root.as_ptr()), None, None, None, None, Some(&mut name)) }.is_ok();
    ok && unsafe { from_wide(name.as_ptr()) } == FS_NAME
}

/// A drive's own name, like `OS`, if it has one. Not for CD drives: asking
/// one without a disc can take a while.
pub(crate) fn drive_label(root: &Path) -> Option<String> {
    let root = wide(&format!("{}\\", root.to_string_lossy().trim_end_matches('\\')));
    if unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) } == DRIVE_CDROM {
        return None;
    }
    let mut label = [0u16; 261];
    unsafe { GetVolumeInformationW(PCWSTR(root.as_ptr()), Some(&mut label), None, None, None, None) }.ok()?;
    Some(unsafe { from_wide(label.as_ptr()) }).filter(|l| !l.trim().is_empty())
}

/// Where other computers' files are shown here, a folder each.
pub(crate) fn computers_folder() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("Otherdesk").join("Computers"))
}

/// A folder to show the computer `name` in: one that isn't there yet, since
/// WinFsp makes it. One left behind by an Otherdesk that ended without
/// taking it away is reused.
fn mount_folder(name: &str) -> Option<PathBuf> {
    let base = computers_folder()?;
    std::fs::create_dir_all(&base).ok()?;
    folders_for(&base, name).find(|folder| {
        if std::fs::symlink_metadata(folder).is_err() {
            return true;
        }
        // Showing nothing now: a computer whose drive is gone (it can't be
        // looked into), or an empty folder.
        let unused = std::fs::read_dir(folder).map_or(true, |mut d| d.next().is_none());
        unused && std::fs::remove_dir(folder).is_ok()
    })
}

/// Makes the empty folder that is at `folder` while its computer isn't
/// connected, so its entry next to This PC still opens. Nothing can be put
/// in it: a backup would end up on this computer and seem to have worked,
/// and the drive couldn't come back there.
fn stand_in(folder: &Path) -> Result<()> {
    // Listing it, looking at it and taking it away; not adding to it.
    const LOOK: u32 = 0x0013_00A9;
    let sid = current_user()?;
    let mut descriptor = security_descriptor(&format!("O:{sid}D:P(A;;{LOOK:#x};;;SY)(A;;{LOOK:#x};;;{sid})"))?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.as_mut_ptr().cast(),
        bInheritHandle: false.into(),
    };
    // SAFETY: the name and the descriptor outlive the call.
    unsafe { CreateDirectoryW(PCWSTR(wide(&folder.to_string_lossy()).as_ptr()), Some(&attributes)) }
        .map_err(|e| PlatformError::Os(format!("making the folder of a computer that is away: {e}")))
}

/// [`stand_in`], for a computer that has an entry next to This PC.
fn stand_in_if_listed(folder: &Path) -> bool {
    sidebar::has(&folder_key(folder)) && stand_in(folder).is_ok()
}

/// Has the empty folders that stand in for computers take nothing, where an
/// older Otherdesk made them. One with something in it stays as it is.
fn close_stand_ins() {
    let Some(folders) = computers_folder().and_then(|base| std::fs::read_dir(base).ok()) else { return };
    for folder in folders.flatten().filter(|f| f.file_type().is_ok_and(|t| t.is_dir())).map(|f| f.path()) {
        // Only an empty one can be taken away.
        if sidebar::has(&folder_key(&folder)) && std::fs::remove_dir(&folder).is_ok() {
            let _ = stand_in(&folder);
        }
    }
}

/// The folders the computer `name` may be shown in, in the order they are
/// tried: its name, then `name (2)` and on, for two computers of one name.
fn folders_for(base: &Path, name: &str) -> impl Iterator<Item = PathBuf> {
    let name: String =
        name.chars().map(|c| if c.is_control() || r#"<>:"/\|?*"#.contains(c) { '_' } else { c }).collect();
    let name = match name.trim_matches([' ', '.']) {
        "" => "Computer".to_owned(),
        name => name.to_owned(),
    };
    let base = base.to_path_buf();
    (1..10).map(move |i| if i == 1 { base.join(&name) } else { base.join(format!("{name} ({i})")) })
}

/// What tells apart the computers shown in folders: the folder's name.
fn folder_key(folder: &Path) -> String {
    folder.file_name().map_or_else(|| folder.to_string_lossy().into_owned(), |n| n.to_string_lossy().into_owned())
}

fn same_path(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| p.to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase();
    norm(a) == norm(b)
}

pub(crate) fn disk_space(root: &Path) -> Option<(u64, u64)> {
    let root: Vec<u16> = root.as_os_str().encode_wide().chain(Some(0)).collect();
    let (mut free, mut total) = (0u64, 0u64);
    unsafe { GetDiskFreeSpaceExW(PCWSTR(root.as_ptr()), Some(&mut free), Some(&mut total), None) }.ok()?;
    Some((total, free))
}

pub(crate) fn set_attributes(path: &Path, attributes: u32) -> Result<()> {
    let attributes = if attributes == 0 { FILE_ATTRIBUTE_NORMAL } else { attributes };
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe { SetFileAttributesW(PCWSTR(wide.as_ptr()), FILE_FLAGS_AND_ATTRIBUTES(attributes)) }
        .map_err(|e| PlatformError::Os(format!("{}: {e}", path.display())))
}

/// Whether the file, empty folder or link at `path` can be deleted: marks it
/// to be, and takes that back.
pub(crate) fn can_delete_here(path: &Path) -> std::io::Result<()> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    const DELETE: u32 = 0x0001_0000;
    // Denied, or open in a program that doesn't share it: this fails.
    let file = std::fs::OpenOptions::new()
        .access_mode(DELETE)
        .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0)
        .open(path)?;
    let mark = |delete: bool| {
        let info = FILE_DISPOSITION_INFO { DeleteFile: delete };
        // SAFETY: a handle we hold, and a structure of the size given.
        unsafe {
            SetFileInformationByHandle(
                HANDLE(file.as_raw_handle()),
                FileDispositionInfo,
                (&raw const info).cast(),
                size_of_val(&info) as u32,
            )
        }
        .map_err(|_| std::io::Error::last_os_error())
    };
    // Running programs, read-only files and folders with something in them.
    mark(true)?;
    mark(false)
}

#[cfg(test)]
mod tests {
    use windows::Win32::Security::Authorization::ConvertSecurityDescriptorToStringSecurityDescriptorW;
    use windows::Win32::Security::DACL_SECURITY_INFORMATION;

    use super::*;

    #[test]
    fn paths_and_details_turn_into_windows_ones() {
        let name = wide("\\C\\Users\\ana");
        assert_eq!(wire_path(name.as_ptr()), "C/Users/ana");
        assert_eq!(wire_path(wide("\\").as_ptr()), "");
        assert_eq!((depth(""), depth("C"), depth("C/x")), (0, 1, 2));
        assert_eq!(split("C/Users/ana"), ("C/Users", "ana"));
        assert_eq!(split("C"), ("", "C"));
        let info = FsInfo {
            name: "a".into(),
            dir: false,
            size: 5000,
            attributes: 0,
            created: 1,
            accessed: 2,
            modified: 3,
            label: None,
        };
        let fi = file_info(&info);
        assert_eq!((fi.file_attributes, fi.allocation_size, fi.last_write_time), (FILE_ATTRIBUTE_NORMAL, 8192, 3));
        let dir = file_info(&FsInfo { dir: true, attributes: 0x400 | 0x2, ..info.clone() });
        assert_eq!(dir.file_attributes, FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT | 0x2);
        assert_eq!(dir.reparse_tag, IO_REPARSE_TAG_SYMLINK, "a link to a folder");
        let link = file_info(&FsInfo { attributes: 0x400 | 0x20, ..info });
        assert_eq!((link.file_attributes, link.reparse_tag), (0x20, 0), "a link to a file shows as the file");
    }

    type Answer = dyn Fn(&FsOp) -> std::result::Result<FsOk, FsError> + Send + Sync;

    /// Answers what a test wants, and keeps what it was asked.
    struct Fake {
        answer: Box<Answer>,
        asked: Mutex<Vec<FsOp>>,
    }

    impl DriveSource for Fake {
        fn call(&self, op: FsOp, _data: &[u8]) -> std::result::Result<(FsOk, Vec<u8>), FsError> {
            let answer = (self.answer)(&op);
            self.asked.lock().unwrap().push(op);
            answer.map(|ok| (ok, Vec::new()))
        }
    }

    /// A volume whose operations can be called as WinFsp does, without it.
    struct Mounted {
        head: FileSystemHead,
        fake: Arc<Fake>,
    }

    impl Mounted {
        fn new(answer: impl Fn(&FsOp) -> std::result::Result<FsOk, FsError> + Send + Sync + 'static) -> Self {
            let fake = Arc::new(Fake { answer: Box::new(answer), asked: Mutex::default() });
            let volume = Volume::new("TEST", fake.clone()).unwrap();
            let user_context = Box::into_raw(Box::new(volume)).cast();
            Mounted { head: FileSystemHead { version: 0, user_context }, fake }
        }

        fn fs(&self) -> Fs {
            (&raw const self.head).cast_mut().cast()
        }

        fn open(&self, name: &str) -> Ctx {
            let (mut ctx, mut info) = (std::ptr::null_mut(), FileInfo::default());
            let status = unsafe { open(self.fs(), wide(name).as_ptr(), 0, 0x10000, &mut ctx, &mut info) };
            assert_eq!(status, STATUS_SUCCESS, "opening {name}");
            ctx
        }

        fn asked(&self) -> Vec<FsOp> {
            std::mem::take(&mut *self.fake.asked.lock().unwrap())
        }
    }

    impl Drop for Mounted {
        fn drop(&mut self) {
            drop(unsafe { Box::from_raw(self.head.user_context.cast::<Volume>()) });
        }
    }

    fn entry(name: &str, dir: bool, attributes: u32) -> FsInfo {
        FsInfo { name: name.into(), dir, size: 0, attributes, created: 0, accessed: 0, modified: 0, label: None }
    }

    #[test]
    fn a_link_is_deleted_without_looking_into_it() {
        for (attributes, status) in [(0x410, STATUS_SUCCESS), (0x10, STATUS_DIRECTORY_NOT_EMPTY)] {
            let m = Mounted::new(move |op| match op {
                FsOp::Stat { .. } => Ok(FsOk::Info(entry("dir", true, attributes))),
                FsOp::List { .. } => Ok(FsOk::List(vec![entry("precious.txt", false, 0x20)])),
                _ => Ok(FsOk::Done),
            });
            let ctx = m.open("\\C\\dir");
            assert_eq!(unsafe { can_delete(m.fs(), ctx, std::ptr::null()) }, status);
            if status == STATUS_SUCCESS {
                assert!(!m.asked().iter().any(|op| matches!(op, FsOp::List { .. })), "looked into a link");
                unsafe { cleanup(m.fs(), ctx, std::ptr::null(), CLEANUP_DELETE) };
                assert_eq!(m.asked(), [FsOp::Delete { path: "C/dir".into(), dir: true }], "asked once already");
            }
            unsafe { close(m.fs(), ctx) };
        }
    }

    #[test]
    fn what_was_renamed_is_deleted_by_its_name_of_now() {
        let m = Mounted::new(|op| match op {
            FsOp::Stat { path } => Ok(FsOk::Info(entry(path, false, 0x20))),
            FsOp::Open { .. } => Ok(FsOk::Opened { handle: 1, info: entry("", false, 0x20) }),
            _ => Ok(FsOk::Done),
        });
        let (one, other) = (m.open("\\C\\a.txt"), m.open("\\C\\A.txt"));
        let inside = m.open("\\C\\dir\\sub\\x.txt");
        let beside = m.open("\\C\\directory\\x.txt");
        let name = |s: &str| wide(s);
        unsafe {
            rename(m.fs(), one, name("\\C\\a.txt").as_ptr(), name("\\C\\b.txt").as_ptr(), 0);
            m.asked();
            let now = name("\\C\\b.txt");
            assert_eq!(can_delete(m.fs(), other, now.as_ptr()), STATUS_SUCCESS);
            cleanup(m.fs(), other, now.as_ptr(), CLEANUP_DELETE);
        }
        let b = || "C/b.txt".to_owned();
        let asked = [FsOp::Rename { from: b(), to: b(), replace: false }, FsOp::Delete { path: b(), dir: false }];
        assert_eq!(m.asked(), asked, "and not what may be called a.txt by now");

        // A folder, and what others have open in it.
        let folder = m.open("\\C\\dir");
        unsafe { rename(m.fs(), folder, name("\\C\\dir").as_ptr(), name("\\D\\new").as_ptr(), 0) };
        let v = unsafe { volume(m.fs()) };
        for (ctx, now) in [(inside, "D/new/sub/x.txt"), (beside, "C/directory/x.txt")] {
            m.asked();
            unsafe { opened(ctx) }.handle(v).unwrap();
            assert_eq!(m.asked(), [FsOp::Open { path: now.into(), write: false, create: false }]);
        }
        for ctx in [one, other, inside, beside, folder] {
            unsafe { close(m.fs(), ctx) };
        }
    }

    #[test]
    fn nothing_is_put_in_the_folder_of_a_computer_that_is_away() {
        let folder = std::env::temp_dir().join(format!("otherdesk-stand-in-{}", std::process::id()));
        stand_in(&folder).unwrap();
        let file = std::fs::write(folder.join("backup.txt"), b"lost");
        let dir = std::fs::create_dir_all(folder.join("C").join("backup"));
        let listed = std::fs::read_dir(&folder).map(|d| d.count());
        let _ = std::fs::remove_file(folder.join("backup.txt"));
        let _ = std::fs::remove_dir_all(folder.join("C"));
        let removed = std::fs::remove_dir(&folder);
        assert!(file.is_err() && dir.is_err(), "{file:?} {dir:?}");
        assert_eq!(listed.expect("it opens"), 0);
        removed.expect("the drive to be able to take its place");
    }

    #[test]
    fn a_listing_from_before_a_change_is_not_kept() {
        // The other computer lists the folder, then the change happens, and
        // only then does the listing arrive.
        let files = Arc::new(Mutex::new(vec![entry("old.txt", false, 0x20)]));
        let (listed, was_listed) = std::sync::mpsc::channel();
        let (go, gone) = std::sync::mpsc::channel::<()>();
        let (slow, gone) = (std::sync::atomic::AtomicBool::new(true), Mutex::new(gone));
        let theirs = files.clone();
        let m = Mounted::new(move |op| match op {
            FsOp::List { .. } => {
                let answer = theirs.lock().unwrap().clone();
                if slow.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    listed.send(()).unwrap();
                    gone.lock().unwrap().recv().unwrap();
                }
                Ok(FsOk::List(answer))
            }
            FsOp::Delete { .. } => {
                theirs.lock().unwrap().clear();
                Ok(FsOk::Done)
            }
            FsOp::Stat { path } => theirs
                .lock()
                .unwrap()
                .iter()
                .find(|e| path.ends_with(&e.name))
                .cloned()
                .map(FsOk::Info)
                .ok_or(FsError::NotFound),
            _ => Ok(FsOk::Done),
        });
        let v = unsafe { volume(m.fs()) };
        let ctx = m.open("\\C\\dir\\old.txt");
        std::thread::scope(|s| {
            let listing = s.spawn(|| v.list("C/dir").unwrap());
            was_listed.recv().unwrap();
            unsafe { cleanup(m.fs(), ctx, std::ptr::null(), CLEANUP_DELETE) };
            go.send(()).unwrap();
            assert_eq!(listing.join().unwrap().len(), 1, "how it was when asked");
        });
        unsafe { close(m.fs(), ctx) };
        assert_eq!(v.stat("C/dir/old.txt"), Err(FsError::NotFound), "deleted since");
        assert_eq!(v.list_again("C/dir").unwrap(), []);
        assert!(v.listings().asked.is_empty());
    }

    #[test]
    fn a_change_is_about_its_folder_and_what_is_in_it() {
        let mut l = Listings::default();
        for path in ["C", "C/a", "C/a/b", "C/a/b/c", "C/ab", "D"] {
            let n = l.ask(path);
            l.answered(n, Some(&[]));
        }
        let n = l.ask("C/A/B");
        l.forget("C/a/B");
        l.answered(n, Some(&[]));
        let mut left: Vec<_> = l.known.keys().map(String::as_str).collect();
        left.sort();
        assert_eq!(left, ["c", "c/ab", "d"]);
    }

    #[test]
    fn a_delete_that_would_fail_is_refused() {
        for (error, status) in [
            (FsError::Denied, STATUS_ACCESS_DENIED),
            (FsError::InUse, STATUS_SHARING_VIOLATION),
            (FsError::NotFound, STATUS_OBJECT_NAME_NOT_FOUND),
        ] {
            let m = Mounted::new(move |op| match op {
                FsOp::Stat { .. } => Ok(FsOk::Info(entry("a.txt", false, 0x20))),
                FsOp::Rename { from, to, .. } if from == to => Err(error.clone()),
                other => panic!("{other:?}"),
            });
            let ctx = m.open("\\C\\a.txt");
            assert_eq!(unsafe { can_delete(m.fs(), ctx, std::ptr::null()) }, status);
            unsafe { close(m.fs(), ctx) };
        }
    }

    #[test]
    fn what_can_be_deleted_is_known_first() {
        let dir = std::env::temp_dir().join(format!("otherdesk-can-delete-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join("a.txt");
        std::fs::write(&file, b"a").unwrap();
        can_delete_here(&file).unwrap();
        assert!(file.exists(), "only asked");
        assert_eq!(can_delete_here(&dir).unwrap_err().raw_os_error(), Some(145), "not empty");
        {
            use std::os::windows::fs::OpenOptionsExt;
            let _open = std::fs::OpenOptions::new().read(true).share_mode(1).open(&file).unwrap();
            assert_eq!(can_delete_here(&file).unwrap_err().raw_os_error(), Some(32), "in use");
        }
        std::fs::remove_file(&file).unwrap();
        can_delete_here(&dir).unwrap();
        std::fs::remove_dir(&dir).expect("only asked");
    }

    #[test]
    fn drives_show_as_drives() {
        // C:\ itself is hidden and a system folder.
        let c = FsInfo {
            name: "C".into(),
            dir: true,
            size: 0,
            attributes: FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM,
            created: 0,
            accessed: 0,
            modified: 0,
            label: Some("OS".into()),
        };
        let shown = as_drive(c.clone());
        assert_eq!(shown.attributes, FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_READONLY);
        let text = |ini: Vec<u8>| {
            let units: Vec<u16> = ini.chunks(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect();
            assert_eq!(units[0], 0xFEFF);
            String::from_utf16(&units[1..]).unwrap()
        };
        let ini = text(disk_ini(&shown));
        assert!(ini.contains("LocalizedResourceName=OS (C:)\r\n"), "{ini}");
        assert!(ini.contains("imageres.dll,-32"), "{ini}");
        let unnamed = text(disk_ini(&FsInfo { label: None, name: "d".into(), ..c.clone() }));
        assert!(unnamed.contains("=Disk (D:)"), "{unnamed}");
        let elsewhere = text(disk_ini(&FsInfo { label: None, name: "root".into(), ..c.clone() }));
        assert!(elsewhere.contains("=root\r\n"), "{elsewhere}");
        assert_eq!(disk_ini_info(&shown).size, disk_ini(&shown).len() as u64);
    }

    #[test]
    fn this_computer_has_drives_and_only_its_user_is_let_in() {
        let drives = drive_letters();
        assert!(drives.contains(&'C'), "{drives:?}");
        let (total, free) = disk_space(Path::new("C:\\")).unwrap();
        assert!(total > 0 && free <= total);
        assert_ne!(file_id(Path::new("C:\\Windows")), file_id(Path::new("C:\\Users")));
        assert_eq!(file_id(Path::new("C:\\Windows")), file_id(Path::new("c:\\WINDOWS\\.")));

        let me = current_user().unwrap();
        assert!(me.starts_with("S-1-"), "{me}");
        // Windows' own reading of it: who is in the list, and nobody else.
        let bytes = security_descriptor(&only_for(&me)).unwrap();
        let (mut text, sd) = (PWSTR::null(), PSECURITY_DESCRIPTOR(bytes.as_ptr().cast_mut().cast()));
        let sddl = unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                sd,
                SDDL_REVISION_1,
                DACL_SECURITY_INFORMATION,
                &mut text,
                None,
            )
            .unwrap();
            let sddl = from_wide(text.0);
            let _ = LocalFree(Some(HLOCAL(text.0.cast())));
            sddl
        };
        assert_eq!(sddl.matches("(A;").count(), 2, "{sddl}");
        assert!(sddl.contains(";;;SY)"), "{sddl}");
    }
}
