//! Files on the Windows clipboard that aren't on this computer yet.
//!
//! The clipboard gets a COM data object offering `FileGroupDescriptorW` (the
//! list of files and folders) and `FileContents` (one stream per file), the
//! way Remote Desktop and Outlook attachments do. Explorer asks for a file's
//! stream only when it pastes it and reads it as it writes the copy, so
//! nothing is transferred until then and files of any size never sit in
//! memory.
//!
//! OLE needs a single-threaded apartment with a message loop for as long as
//! the object is on the clipboard: [`OleThread`] is that thread, and Explorer's
//! calls into our objects arrive on it.

#![allow(unsafe_code)]

use std::io::Read;
use std::mem::ManuallyDrop;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::{
    DV_E_DVASPECT, DV_E_FORMATETC, DV_E_LINDEX, DV_E_TYMED, E_NOTIMPL, FILETIME, HGLOBAL, LPARAM,
    OLE_E_ADVISENOTSUPPORTED, S_OK, STG_E_ACCESSDENIED, STG_E_INVALIDFUNCTION, STG_E_READFAULT, WPARAM,
};
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows::Win32::System::Com::{
    CoTaskMemAlloc, DATADIR_GET, DVASPECT_CONTENT, FORMATETC, IAdviseSink, IDataObject, IDataObject_Impl,
    IEnumFORMATETC, IEnumSTATDATA, ISequentialStream_Impl, IStream, IStream_Impl, LOCKTYPE, STATFLAG, STATFLAG_NONAME,
    STATSTG, STGC, STGMEDIUM, STGMEDIUM_0, STGTY_STREAM, STREAM_SEEK, STREAM_SEEK_CUR, STREAM_SEEK_END,
    STREAM_SEEK_SET, TYMED_HGLOBAL, TYMED_ISTREAM,
};
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::{DROPEFFECT_COPY, OleInitialize, OleSetClipboard, ReleaseStgMedium};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Shell::{
    CFSTR_FILECONTENTS, CFSTR_FILEDESCRIPTORW, CFSTR_PREFERREDDROPEFFECT, FD_ATTRIBUTES, FD_FILESIZE, FD_PROGRESSUI,
    FD_UNICODE, FD_WRITESTIME, FILEDESCRIPTORW, FILEGROUPDESCRIPTORW, SHCreateStdEnumFmtEtc,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW, TranslateMessage, WM_APP,
};
use windows::core::{BOOL, HRESULT, Ref, implement};

use crate::Result;
use crate::clipboard::{FileSource, VirtualFile, os_error};

/// With `OTHERDESK_TRACE` set, logs what Explorer asks of the files we put
/// on the clipboard: to stderr when it is `1`, otherwise appended to the
/// file it names (the app has no console).
macro_rules! trace {
    ($($t:tt)*) => {
        if std::env::var_os("OTHERDESK_TRACE").is_some() {
            trace_line(format!($($t)*));
        }
    };
}

pub(crate) fn trace_line(line: String) {
    use std::io::Write;
    let Some(to) = std::env::var_os("OTHERDESK_TRACE") else { return };
    let at = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let line = format!("{}.{:03} {line}", at.as_secs(), at.subsec_millis());
    if to == "1" {
        eprintln!("otherdesk trace: {line}");
    } else if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(to) {
        let _ = writeln!(f, "{line}");
    }
}

/// A problem pasting: always on stderr, and in the trace.
fn complain(what: String) {
    eprintln!("otherdesk: {what}");
    trace!("{what}");
}

/// Longest name Explorer takes in a file descriptor, in UTF-16 units,
/// including the terminating zero.
const MAX_NAME: usize = 260;

struct Put {
    files: Vec<VirtualFile>,
    source: Arc<dyn FileSource>,
    done: mpsc::Sender<Result<()>>,
}

/// The thread that owns what we put on the clipboard.
pub(crate) struct OleThread {
    thread_id: u32,
    commands: mpsc::Sender<Put>,
}

impl OleThread {
    pub fn start() -> Result<Self> {
        let (commands, inbox) = mpsc::channel::<Put>();
        let (started, ready) = mpsc::channel();
        std::thread::Builder::new()
            .name("otherdesk-ole".into())
            .spawn(move || {
                // SAFETY: plain Win32 calls on this thread's own message queue.
                let id = unsafe {
                    if let Err(e) = OleInitialize(None) {
                        let _ = started.send(Err(os_error("starting OLE", e)));
                        return;
                    }
                    // Creates the message queue, so PostThreadMessage works.
                    let mut msg = MSG::default();
                    let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
                    GetCurrentThreadId()
                };
                let _ = started.send(Ok(id));
                let formats = Formats::register();
                let mut msg = MSG::default();
                // SAFETY: the standard message loop; OLE's hidden clipboard
                // window lives on this thread and needs it.
                while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
                    if msg.message == WM_APP {
                        while let Ok(put) = inbox.try_recv() {
                            let _ = put.done.send(set_clipboard(formats, put.files, put.source));
                        }
                        continue;
                    }
                    unsafe {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            })
            .map_err(|e| os_error("starting the clipboard thread", e))?;
        let thread_id = ready.recv().map_err(|e| os_error("starting the clipboard thread", e))??;
        Ok(OleThread { thread_id, commands })
    }

    pub fn put_on_clipboard(&self, files: Vec<VirtualFile>, source: Arc<dyn FileSource>) -> Result<()> {
        let (done, result) = mpsc::channel();
        let gone = || os_error("putting files on the clipboard", "the clipboard thread stopped");
        self.commands.send(Put { files, source, done }).map_err(|_| gone())?;
        // SAFETY: wakes the thread's message loop; no pointers are passed.
        unsafe { PostThreadMessageW(self.thread_id, WM_APP, WPARAM(0), LPARAM(0)) }
            .map_err(|e| os_error("putting files on the clipboard", e))?;
        result.recv().map_err(|_| gone())?
    }
}

fn set_clipboard(formats: Formats, files: Vec<VirtualFile>, source: Arc<dyn FileSource>) -> Result<()> {
    // Leave out paths Explorer can't create (empty ones, or longer than a
    // descriptor holds), keeping track of which descriptor is which file.
    let shown: Vec<usize> = (0..files.len())
        .filter(|&i| !files[i].path.is_empty() && name_utf16(&files[i].path).len() < MAX_NAME)
        .collect();
    if shown.len() < files.len() {
        eprintln!("otherdesk: {} paths are too long to paste and were left out", files.len() - shown.len());
    }
    trace!("putting {} files and folders on the clipboard", shown.len());
    let object: IDataObject = DataObject { files, shown, source, formats }.into();
    // SAFETY: hands a valid COM object to OLE, on this STA thread.
    unsafe { OleSetClipboard(&object) }.map_err(|e| os_error("putting files on the clipboard", e))
}

fn name_utf16(path: &str) -> Vec<u16> {
    path.replace('/', "\\").encode_utf16().collect()
}

fn filetime(t: Option<SystemTime>) -> FILETIME {
    // FILETIME counts 100 ns steps since 1601.
    const FROM_1601_TO_1970: u64 = 116_444_736_000_000_000;
    let ticks = t
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| FROM_1601_TO_1970 + (d.as_nanos() / 100) as u64);
    FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 }
}

#[derive(Clone, Copy)]
struct Formats {
    descriptor: u16,
    contents: u16,
    drop_effect: u16,
}

impl Formats {
    fn register() -> Self {
        // SAFETY: registers well-known format names; returns 0 on failure,
        // which matches no request.
        let id = |name| unsafe { RegisterClipboardFormatW(name) } as u16;
        Formats {
            descriptor: id(CFSTR_FILEDESCRIPTORW),
            contents: id(CFSTR_FILECONTENTS),
            drop_effect: id(CFSTR_PREFERREDDROPEFFECT),
        }
    }

    fn list(self) -> [FORMATETC; 3] {
        let f = |cf, tymed: i32| FORMATETC {
            cfFormat: cf,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: tymed as u32,
        };
        [f(self.descriptor, TYMED_HGLOBAL.0), f(self.contents, TYMED_ISTREAM.0), f(self.drop_effect, TYMED_HGLOBAL.0)]
    }
}

#[implement(IDataObject)]
struct DataObject {
    files: Vec<VirtualFile>,
    /// `files` index of each descriptor.
    shown: Vec<usize>,
    source: Arc<dyn FileSource>,
    formats: Formats,
}

impl DataObject {
    /// Which file a request is for, or why it can't be answered.
    fn check(&self, fmt: &FORMATETC) -> std::result::Result<Want, HRESULT> {
        if fmt.dwAspect != DVASPECT_CONTENT.0 {
            return Err(DV_E_DVASPECT);
        }
        let wants = |tymed: i32| fmt.tymed & tymed as u32 != 0;
        if fmt.cfFormat == self.formats.descriptor {
            return if wants(TYMED_HGLOBAL.0) { Ok(Want::Descriptor) } else { Err(DV_E_TYMED) };
        }
        if fmt.cfFormat == self.formats.drop_effect {
            return if wants(TYMED_HGLOBAL.0) { Ok(Want::DropEffect) } else { Err(DV_E_TYMED) };
        }
        if fmt.cfFormat == self.formats.contents {
            if !wants(TYMED_ISTREAM.0) {
                return Err(DV_E_TYMED);
            }
            let file = usize::try_from(fmt.lindex).ok().and_then(|i| self.shown.get(i).copied());
            return match file {
                Some(i) if !self.files[i].dir => Ok(Want::Contents(i)),
                _ => Err(DV_E_LINDEX),
            };
        }
        Err(DV_E_FORMATETC)
    }

    fn descriptor(&self) -> Vec<u8> {
        let flags = [FD_ATTRIBUTES, FD_FILESIZE, FD_WRITESTIME, FD_PROGRESSUI, FD_UNICODE]
            .iter()
            .fold(0, |a, f| a | f.0 as u32);
        let descriptors: Vec<FILEDESCRIPTORW> = self
            .shown
            .iter()
            .map(|&i| {
                let file = &self.files[i];
                let mut name = [0u16; MAX_NAME];
                let utf16 = name_utf16(&file.path);
                name[..utf16.len()].copy_from_slice(&utf16);
                // The struct is packed: fields are assigned whole, never borrowed.
                FILEDESCRIPTORW {
                    dwFlags: flags,
                    dwFileAttributes: if file.dir { FILE_ATTRIBUTE_DIRECTORY.0 } else { FILE_ATTRIBUTE_NORMAL.0 },
                    ftLastWriteTime: filetime(file.modified),
                    nFileSizeHigh: (file.size >> 32) as u32,
                    nFileSizeLow: file.size as u32,
                    cFileName: name,
                    ..Default::default()
                }
            })
            .collect();
        // FILEGROUPDESCRIPTORW: a count, then that many descriptors.
        let offset = std::mem::offset_of!(FILEGROUPDESCRIPTORW, fgd);
        let mut bytes = vec![0u8; offset];
        bytes[..4].copy_from_slice(&(descriptors.len() as u32).to_ne_bytes());
        // SAFETY: FILEDESCRIPTORW is plain data; this views the vector's
        // initialised elements as bytes.
        bytes.extend_from_slice(unsafe {
            std::slice::from_raw_parts(descriptors.as_ptr().cast::<u8>(), std::mem::size_of_val(descriptors.as_slice()))
        });
        bytes
    }
}

enum Want {
    Descriptor,
    Contents(usize),
    DropEffect,
}

fn hglobal(bytes: &[u8]) -> windows::core::Result<STGMEDIUM> {
    // SAFETY: allocates, fills and unlocks a block of exactly `bytes.len()`
    // bytes; the receiver frees it with ReleaseStgMedium.
    unsafe {
        let h: HGLOBAL = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1))?;
        let p = GlobalLock(h).cast::<u8>();
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        // Reports an "error" when the block is no longer locked, which is
        // what we want.
        let _ = GlobalUnlock(h);
        Ok(STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 { hGlobal: h },
            pUnkForRelease: ManuallyDrop::new(None),
        })
    }
}

impl IDataObject_Impl for DataObject_Impl {
    fn GetData(&self, pformatetcin: *const FORMATETC) -> windows::core::Result<STGMEDIUM> {
        // SAFETY: COM passes a valid FORMATETC.
        let fmt = unsafe { pformatetcin.as_ref() }.ok_or(DV_E_FORMATETC)?;
        trace!("GetData cf={} lindex={} tymed={} -> {:?}", fmt.cfFormat, fmt.lindex, fmt.tymed, self.check(fmt).err());
        match self.check(fmt)? {
            Want::Descriptor => hglobal(&self.descriptor()),
            Want::DropEffect => hglobal(&DROPEFFECT_COPY.0.to_ne_bytes()),
            Want::Contents(i) => {
                let file = &self.files[i];
                let stream: IStream = Stream {
                    name: file.path.rsplit('/').next().unwrap_or(&file.path).to_owned(),
                    size: file.size,
                    modified: file.modified,
                    index: i,
                    source: self.source.clone(),
                    state: Mutex::new(StreamState { pos: 0, open: None }),
                }
                .into();
                Ok(STGMEDIUM {
                    tymed: TYMED_ISTREAM.0 as u32,
                    u: STGMEDIUM_0 { pstm: ManuallyDrop::new(Some(stream)) },
                    pUnkForRelease: ManuallyDrop::new(None),
                })
            }
        }
    }

    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn QueryGetData(&self, pformatetc: *const FORMATETC) -> HRESULT {
        // SAFETY: COM passes a valid FORMATETC.
        match unsafe { pformatetc.as_ref() } {
            Some(fmt) => {
                trace!(
                    "QueryGetData cf={} lindex={} tymed={} -> {:?}",
                    fmt.cfFormat,
                    fmt.lindex,
                    fmt.tymed,
                    self.check(fmt).err()
                );
                self.check(fmt).map_or_else(|e| e, |_| S_OK)
            }
            None => DV_E_FORMATETC,
        }
    }

    fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, _: *mut FORMATETC) -> HRESULT {
        E_NOTIMPL
    }

    fn SetData(
        &self,
        pformatetc: *const FORMATETC,
        pmedium: *const STGMEDIUM,
        frelease: BOOL,
    ) -> windows::core::Result<()> {
        // Explorer tells us how the paste went ("Performed DropEffect" and
        // the like). We don't need it, but taking the medium means freeing it.
        // SAFETY: COM passes a valid FORMATETC.
        trace!("SetData cf={:?}", unsafe { pformatetc.as_ref() }.map(|f| f.cfFormat));
        if frelease.as_bool() && !pmedium.is_null() {
            // SAFETY: with `frelease` set the medium is ours to release.
            unsafe { ReleaseStgMedium(pmedium.cast_mut()) };
        }
        Ok(())
    }

    fn EnumFormatEtc(&self, dwdirection: u32) -> windows::core::Result<IEnumFORMATETC> {
        trace!("EnumFormatEtc {dwdirection}");
        if dwdirection != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        // SAFETY: the shell copies the array into the enumerator.
        unsafe { SHCreateStdEnumFmtEtc(&self.formats.list()) }
    }

    fn DAdvise(&self, _: *const FORMATETC, _: u32, _: Ref<IAdviseSink>) -> windows::core::Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn DUnadvise(&self, _: u32) -> windows::core::Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn EnumDAdvise(&self) -> windows::core::Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

/// One file's contents, read from the [`FileSource`] as Explorer asks.
#[implement(IStream)]
struct Stream {
    name: String,
    size: u64,
    modified: Option<SystemTime>,
    index: usize,
    source: Arc<dyn FileSource>,
    state: Mutex<StreamState>,
}

struct StreamState {
    /// Where the next read starts.
    pos: u64,
    /// The open source and how far it has read.
    open: Option<(u64, Box<dyn Read + Send>)>,
}

impl Stream {
    /// Fills `buf` from the current position; fewer bytes only at the end
    /// of the file, or after an error that leaves part of `buf` filled.
    fn read_into(&self, buf: &mut [u8]) -> std::result::Result<usize, HRESULT> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut filled = 0;
        while filled < buf.len() && st.pos < self.size {
            let pos = st.pos;
            // Open (again) where we are: the first read, or after a seek.
            if st.open.as_ref().map(|(at, _)| *at) != Some(pos) {
                st.open = None;
                match self.source.open(self.index, pos) {
                    Ok(reader) => st.open = Some((pos, reader)),
                    Err(e) => {
                        complain(format!("could not fetch {}: {e}", self.name));
                        return if filled > 0 { Ok(filled) } else { Err(STG_E_READFAULT) };
                    }
                }
            }
            let want = (buf.len() - filled).min(usize::try_from(self.size - pos).unwrap_or(usize::MAX));
            let (at, reader) = st.open.as_mut().expect("opened above");
            match reader.read(&mut buf[filled..filled + want]) {
                Ok(0) => {
                    complain(format!("{} ended early", self.name));
                    st.open = None;
                    return if filled > 0 { Ok(filled) } else { Err(STG_E_READFAULT) };
                }
                Ok(n) => {
                    *at += n as u64;
                    st.pos += n as u64;
                    filled += n;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => {
                    complain(format!("lost {} while pasting it: {e}", self.name));
                    st.open = None;
                    return if filled > 0 { Ok(filled) } else { Err(STG_E_READFAULT) };
                }
            }
        }
        Ok(filled)
    }
}

impl ISequentialStream_Impl for Stream_Impl {
    fn Read(&self, pv: *mut core::ffi::c_void, cb: u32, pcbread: *mut u32) -> HRESULT {
        if pv.is_null() {
            return STG_E_INVALIDFUNCTION;
        }
        // SAFETY: COM gives a buffer of `cb` bytes.
        let buf = unsafe { std::slice::from_raw_parts_mut(pv.cast::<u8>(), cb as usize) };
        let (n, hr) = match self.read_into(buf) {
            Ok(n) => (n, S_OK),
            Err(hr) => (0, hr),
        };
        trace!("Read {} {cb} -> {n} {hr:?}", self.name);
        if !pcbread.is_null() {
            // SAFETY: COM gives somewhere to write the count, or null.
            unsafe { *pcbread = n as u32 };
        }
        hr
    }

    fn Write(&self, _: *const core::ffi::c_void, _: u32, _: *mut u32) -> HRESULT {
        STG_E_ACCESSDENIED
    }
}

impl IStream_Impl for Stream_Impl {
    fn Seek(&self, dlibmove: i64, dworigin: STREAM_SEEK, plibnewposition: *mut u64) -> windows::core::Result<()> {
        trace!("Seek {} {dlibmove} {}", self.name, dworigin.0);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let base = match dworigin {
            STREAM_SEEK_SET => 0,
            STREAM_SEEK_CUR => st.pos as i128,
            STREAM_SEEK_END => self.size as i128,
            _ => return Err(STG_E_INVALIDFUNCTION.into()),
        };
        let new = u64::try_from(base + dlibmove as i128).map_err(|_| STG_E_INVALIDFUNCTION)?;
        st.pos = new;
        if !plibnewposition.is_null() {
            // SAFETY: COM gives somewhere to write the position, or null.
            unsafe { *plibnewposition = new };
        }
        Ok(())
    }

    fn SetSize(&self, _: u64) -> windows::core::Result<()> {
        Err(STG_E_ACCESSDENIED.into())
    }

    fn CopyTo(
        &self,
        pstm: Ref<IStream>,
        cb: u64,
        pcbread: *mut u64,
        pcbwritten: *mut u64,
    ) -> windows::core::Result<()> {
        trace!("CopyTo {} {cb}", self.name);
        let target = pstm.ok()?;
        let mut buf = vec![0u8; 1 << 20];
        let (mut read, mut written) = (0u64, 0u64);
        while read < cb {
            let want = (cb - read).min(buf.len() as u64) as usize;
            let n = self.read_into(&mut buf[..want])?;
            if n == 0 {
                break;
            }
            read += n as u64;
            let mut done = 0u32;
            // SAFETY: writes from our own buffer of at least `n` bytes.
            unsafe { target.Write(buf.as_ptr().cast(), n as u32, Some(&mut done)) }.ok()?;
            written += u64::from(done);
        }
        // SAFETY: COM gives somewhere to write each count, or null.
        unsafe {
            if !pcbread.is_null() {
                *pcbread = read;
            }
            if !pcbwritten.is_null() {
                *pcbwritten = written;
            }
        }
        Ok(())
    }

    fn Commit(&self, _: &STGC) -> windows::core::Result<()> {
        Ok(())
    }

    fn Revert(&self) -> windows::core::Result<()> {
        Ok(())
    }

    fn LockRegion(&self, _: u64, _: u64, _: &LOCKTYPE) -> windows::core::Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }

    fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> windows::core::Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }

    fn Stat(&self, pstatstg: *mut STATSTG, grfstatflag: &STATFLAG) -> windows::core::Result<()> {
        // SAFETY: COM gives a STATSTG to fill.
        let stat = unsafe { pstatstg.as_mut() }.ok_or(STG_E_INVALIDFUNCTION)?;
        trace!("Stat {} {}", self.name, grfstatflag.0);
        *stat = STATSTG {
            r#type: STGTY_STREAM.0 as u32,
            cbSize: self.size,
            mtime: filetime(self.modified),
            ..Default::default()
        };
        if grfstatflag.0 & STATFLAG_NONAME.0 == 0 {
            let name: Vec<u16> = self.name.encode_utf16().chain([0]).collect();
            // SAFETY: the caller frees the name with CoTaskMemFree; the
            // allocation holds exactly `name`.
            unsafe {
                let p = CoTaskMemAlloc(name.len() * 2).cast::<u16>();
                if !p.is_null() {
                    std::ptr::copy_nonoverlapping(name.as_ptr(), p, name.len());
                    stat.pwcsName = windows::core::PWSTR(p);
                }
            }
        }
        Ok(())
    }

    fn Clone(&self) -> windows::core::Result<IStream> {
        Err(E_NOTIMPL.into())
    }
}
