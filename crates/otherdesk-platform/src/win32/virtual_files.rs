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
//! calls into the data object arrive on it. It must never be kept waiting:
//! Windows asks it something each time anyone copies. So the streams, which
//! wait for the other computer, live in the multithreaded apartment instead
//! (see [`Streams`]), where each call gets a thread of its own.

#![allow(unsafe_code)]

use std::io::Read;
use std::mem::ManuallyDrop;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::{
    DV_E_DVASPECT, DV_E_FORMATETC, DV_E_LINDEX, DV_E_TYMED, E_NOTIMPL, E_UNEXPECTED, FILETIME, HGLOBAL, LPARAM,
    OLE_E_ADVISENOTSUPPORTED, S_OK, STG_E_ACCESSDENIED, STG_E_INVALIDFUNCTION, STG_E_READFAULT, WPARAM,
};
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemAlloc, DATADIR_GET, DVASPECT_CONTENT, FORMATETC, IAdviseSink,
    IDataObject, IDataObject_Impl, IEnumFORMATETC, IEnumSTATDATA, ISequentialStream_Impl, IStream, IStream_Impl,
    LOCKTYPE, STATFLAG, STATFLAG_NONAME, STATSTG, STGC, STGMEDIUM, STGMEDIUM_0, STGTY_STREAM, STREAM_SEEK,
    STREAM_SEEK_CUR, STREAM_SEEK_END, STREAM_SEEK_SET, TYMED_HGLOBAL, TYMED_ISTREAM,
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
use windows::core::{AgileReference, BOOL, HRESULT, Interface, Ref, implement};

use super::change_count;
use crate::Result;
use crate::clipboard::{FileSource, FilesPut, VirtualFile, os_error};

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

/// Longest name Explorer takes in a file descriptor, in UTF-16 units,
/// including the terminating zero.
const MAX_NAME: usize = 260;

struct Put {
    files: Vec<VirtualFile>,
    source: Arc<dyn FileSource>,
    /// The clipboard's change count when this was asked for.
    count: u64,
    done: mpsc::Sender<Result<u64>>,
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
                let streams = match Streams::start() {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = started.send(Err(e));
                        return;
                    }
                };
                let _ = started.send(Ok(id));
                let formats = Formats::register();
                // What we put on the clipboard last.
                let mut ours: Option<IDataObject> = None;
                let mut msg = MSG::default();
                // SAFETY: the standard message loop; OLE's hidden clipboard
                // window lives on this thread and needs it.
                while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
                    if msg.message == WM_APP {
                        // Only the newest matters.
                        let mut newest: Option<Put> = None;
                        while let Ok(put) = inbox.try_recv() {
                            if let Some(older) = newest.replace(put) {
                                let _ = older.done.send(Ok(older.count));
                            }
                        }
                        let Some(put) = newest else { continue };
                        let current = ours.as_ref().is_some_and(on_clipboard);
                        if outdated(put.count, change_count(), current) {
                            trace!("something else was copied before these files got on the clipboard");
                            ours = None;
                            let _ = put.done.send(Ok(put.count));
                            continue;
                        }
                        let object = data_object(formats, put.files, put.source, streams.clone());
                        // SAFETY: hands a valid COM object to OLE, on this STA thread.
                        let set = unsafe { OleSetClipboard(&object) }
                            .map(|()| change_count())
                            .map_err(|e| os_error("putting files on the clipboard", e));
                        if set.is_ok() {
                            ours = Some(object);
                        }
                        let _ = put.done.send(set);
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

    pub fn put_on_clipboard(&self, files: Vec<VirtualFile>, source: Arc<dyn FileSource>) -> Result<FilesPut> {
        let (done, outcome) = mpsc::channel();
        self.commands
            .send(Put { files, source, count: change_count(), done })
            .map_err(|_| os_error("putting files on the clipboard", "the clipboard thread stopped"))?;
        // SAFETY: wakes the thread's message loop; no pointers are passed.
        unsafe { PostThreadMessageW(self.thread_id, WM_APP, WPARAM(0), LPARAM(0)) }
            .map_err(|e| os_error("putting files on the clipboard", e))?;
        Ok(FilesPut::later(outcome))
    }
}

/// Whether `object`, put on the clipboard by this thread, is still there.
fn on_clipboard(object: &IDataObject) -> bool {
    // The `windows` crate's own takes the answer "no" for a success.
    #[link(name = "ole32")]
    unsafe extern "system" {
        fn OleIsCurrentClipboard(object: *mut core::ffi::c_void) -> HRESULT;
    }
    // SAFETY: only compares the pointer with what it has.
    unsafe { OleIsCurrentClipboard(object.as_raw()) == S_OK }
}

/// Whether files that were to be put on the clipboard at change count
/// `asked` came too late, now that it is at `now`: something newer is on
/// it. Not when that is what we put there ourselves (`ours`).
fn outdated(asked: u64, now: u64, ours: bool) -> bool {
    asked != now && !ours
}

/// Makes the streams files are read from, in the multithreaded apartment.
#[derive(Clone)]
struct Streams(mpsc::Sender<(Stream, mpsc::Sender<windows::core::Result<AgileReference<IStream>>>)>);

impl Streams {
    /// Starts the thread that makes them. It stays, for as long as anyone
    /// may ask: the apartment ends with its last thread.
    fn start() -> Result<Self> {
        let (commands, inbox) = mpsc::channel::<(Stream, mpsc::Sender<_>)>();
        std::thread::Builder::new()
            .name("otherdesk-paste".into())
            .spawn(move || {
                // SAFETY: a new thread, that doesn't use COM otherwise.
                let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
                while let Ok((stream, made)) = inbox.recv() {
                    let _ = made.send(AgileReference::new(&IStream::from(stream)));
                }
            })
            .map_err(|e| os_error("starting the paste thread", e))?;
        Ok(Streams(commands))
    }

    /// `stream` for a caller in this thread's apartment to pass on. Calls to
    /// it don't come through here.
    fn make(&self, stream: Stream) -> windows::core::Result<IStream> {
        let (made, result) = mpsc::channel();
        self.0.send((stream, made)).map_err(|_| E_UNEXPECTED)?;
        result.recv().map_err(|_| E_UNEXPECTED)??.resolve()
    }
}

fn data_object(
    formats: Formats,
    files: Vec<VirtualFile>,
    source: Arc<dyn FileSource>,
    streams: Streams,
) -> IDataObject {
    // Leave out paths Explorer can't create (empty ones, or longer than a
    // descriptor holds), keeping track of which descriptor is which file.
    let shown: Vec<usize> = (0..files.len())
        .filter(|&i| !files[i].path.is_empty() && name_utf16(&files[i].path).len() < MAX_NAME)
        .collect();
    if shown.len() < files.len() {
        eprintln!("otherdesk: {} paths are too long to paste and were left out", files.len() - shown.len());
    }
    trace!("putting {} files and folders on the clipboard", shown.len());
    DataObject { files, shown, source, formats, streams }.into()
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

// Not agile, like the thread it belongs to.
#[implement(IDataObject, Agile = false)]
struct DataObject {
    files: Vec<VirtualFile>,
    /// `files` index of each descriptor.
    shown: Vec<usize>,
    source: Arc<dyn FileSource>,
    formats: Formats,
    streams: Streams,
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
                let stream = self.streams.make(Stream {
                    name: file.path.rsplit('/').next().unwrap_or(&file.path).to_owned(),
                    size: file.size,
                    modified: file.modified,
                    index: i,
                    source: self.source.clone(),
                    state: Mutex::new(StreamState { pos: 0, open: None, whole: false }),
                })?;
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

/// One file's contents, read from the [`FileSource`] as Explorer asks. Not
/// agile: whoever gets it from another apartment calls it in this one.
#[implement(IStream, Agile = false)]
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
    /// The file was seen to end where it should.
    whole: bool,
}

impl Stream {
    /// Fills `buf` from the current position; fewer bytes only at the end
    /// of the file. When that can't be, nothing was read: programs take
    /// fewer bytes for the end of the file, and would keep half of it as if
    /// it were whole.
    fn read_into(&self, buf: &mut [u8]) -> std::result::Result<usize, HRESULT> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let start = st.pos;
        self.fill(&mut st, buf).map_err(|why| {
            // Without the names: this may end up in a log.
            eprintln!("otherdesk: could not paste a file from another computer: {}", why.kind());
            trace!("could not paste {}: {why}", self.name);
            st.pos = start;
            st.open = None;
            STG_E_READFAULT
        })
    }

    fn fill(&self, st: &mut StreamState, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut filled = 0;
        while filled < buf.len() && st.pos < self.size {
            let want = (buf.len() - filled).min(usize::try_from(self.size - st.pos).unwrap_or(usize::MAX));
            let n = self.read_some(st, &mut buf[filled..filled + want])?;
            if n == 0 {
                let why = "it is shorter than when it was copied";
                return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, why));
            }
            filled += n;
        }
        // It has grown since it was copied if there is more: what we have is
        // then only the start of it.
        if st.pos == self.size && !st.whole && !buf.is_empty() {
            if self.read_some(st, &mut [0])? > 0 {
                let why = "it is longer than when it was copied";
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, why));
            }
            st.whole = true;
            st.open = None;
        }
        Ok(filled)
    }

    /// Reads from the current position on, opening the source there for the
    /// first read, or after a seek.
    fn read_some(&self, st: &mut StreamState, buf: &mut [u8]) -> std::io::Result<usize> {
        if st.open.as_ref().map(|(at, _)| *at) != Some(st.pos) {
            st.open = None;
            st.open = Some((st.pos, self.source.open(self.index, st.pos)?));
        }
        let (at, reader) = st.open.as_mut().expect("opened above");
        loop {
            match reader.read(buf) {
                Ok(n) => {
                    *at += n as u64;
                    st.pos += n as u64;
                    return Ok(n);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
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

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::time::Duration;

    use windows::Win32::UI::WindowsAndMessaging::WM_QUIT;

    use super::*;

    /// A file as it is now, whatever it was when it was copied.
    struct Now(&'static [u8]);

    impl FileSource for Now {
        fn open(&self, _index: usize, offset: u64) -> std::io::Result<Box<dyn Read + Send>> {
            Ok(Box::new(Cursor::new(&self.0[offset as usize..])))
        }
    }

    fn stream(size: u64, source: Arc<dyn FileSource>) -> Stream {
        let state = Mutex::new(StreamState { pos: 0, open: None, whole: false });
        Stream { name: "a.txt".into(), size, modified: None, index: 0, source, state }
    }

    #[test]
    fn a_file_that_changed_size_is_not_pasted() {
        let mut buf = [0u8; 100];
        let same = stream(5, Arc::new(Now(b"hello")));
        assert_eq!(same.read_into(&mut buf[..3]), Ok(3));
        assert_eq!(same.read_into(&mut buf[3..]), Ok(2));
        assert_eq!((&buf[..5], same.read_into(&mut [0; 9])), (&b"hello"[..], Ok(0)));

        for (size, now) in [(5, &b"hello, longer"[..]), (5, b"hel"), (0, b"no longer empty")] {
            let changed = stream(size, Arc::new(Now(now)));
            assert_eq!(changed.read_into(&mut buf), Err(STG_E_READFAULT), "{size} bytes, now {}", now.len());
            // And still not when asked again, or in small pieces.
            assert_eq!(changed.read_into(&mut buf), Err(STG_E_READFAULT));
            let changed = stream(size, Arc::new(Now(now)));
            let mut left = 100;
            while left > 0 && changed.read_into(&mut buf[..1]).is_ok() {
                left -= 1;
            }
            assert!(left > 0, "read to an end that isn't one");
        }
        assert_eq!(stream(0, Arc::new(Now(b""))).read_into(&mut buf), Ok(0));
    }

    #[test]
    fn a_newer_copy_is_not_replaced_by_late_files() {
        assert!(!outdated(7, 7, false), "nothing happened meanwhile");
        assert!(outdated(7, 9, false), "something else was copied");
        assert!(!outdated(7, 9, true), "only files of ours got there first");
    }

    /// A file whose contents don't come until the test lets them.
    struct Stalled {
        asked: mpsc::Sender<()>,
        go: Mutex<mpsc::Receiver<()>>,
    }

    impl FileSource for Stalled {
        fn open(&self, _index: usize, offset: u64) -> std::io::Result<Box<dyn Read + Send>> {
            let _ = self.asked.send(());
            let _ = self.go.lock().unwrap().recv_timeout(Duration::from_secs(30));
            Ok(Box::new(Cursor::new(&b"late"[offset as usize..])))
        }
    }

    /// As between Explorer and us, but in this process and without the
    /// clipboard: a paste that waits for the other computer doesn't keep the
    /// OLE thread, which everyone who copies or pastes needs.
    #[test]
    fn a_stalled_paste_leaves_the_ole_thread_free() {
        let (asked, was_asked) = mpsc::channel();
        let (go, gone) = mpsc::channel();
        let (ready, object) = mpsc::channel();
        let ole = std::thread::spawn(move || {
            let file = VirtualFile { path: "a.txt".into(), dir: false, size: 4, modified: None };
            let source = Arc::new(Stalled { asked, go: Mutex::new(gone) });
            unsafe {
                OleInitialize(None).unwrap();
                let data = data_object(Formats::register(), vec![file], source, Streams::start().unwrap());
                // As to another process: calls come back to this thread.
                ready.send((AgileReference::new(&data).unwrap(), GetCurrentThreadId())).unwrap();
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    DispatchMessageW(&msg);
                }
            }
        });
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.unwrap();
        let (object, ole_id) = object.recv().unwrap();
        let data = object.resolve().unwrap();
        let formats = Formats::register();
        let contents = FORMATETC { lindex: 0, ..formats.list()[1] };
        let medium = unsafe { data.GetData(&contents) }.unwrap();
        let file = AgileReference::new(unsafe { medium.u.pstm.as_ref() }.unwrap()).unwrap();
        let paste = std::thread::spawn(move || {
            unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.unwrap();
            let (mut buf, mut n) = ([0u8; 10], 0);
            let hr = unsafe { file.resolve().unwrap().Read(buf.as_mut_ptr().cast(), 10, Some(&mut n)) };
            (hr, buf[..n as usize].to_vec())
        });
        was_asked.recv_timeout(Duration::from_secs(10)).expect("the paste to start");

        let (answered, answer) = mpsc::channel();
        std::thread::spawn(move || {
            unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.unwrap();
            let list = unsafe { object.resolve().unwrap().QueryGetData(&formats.list()[0]) };
            let _ = answered.send(list);
        });
        let list = answer.recv_timeout(Duration::from_secs(10));
        // One for the start of the file, one more in case it is opened again.
        let _ = (go.send(()), go.send(()));
        assert_eq!(list.expect("the OLE thread to answer during a paste"), S_OK);
        assert_eq!(paste.join().unwrap(), (S_OK, b"late".to_vec()));
        unsafe { PostThreadMessageW(ole_id, WM_QUIT, WPARAM(0), LPARAM(0)) }.unwrap();
        ole.join().unwrap();
    }
}
