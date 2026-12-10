//! The pictures from the app to its camera: shared memory that the media
//! source makes when an app starts the camera, and the app opens and writes
//! each picture to.
//!
//! The source runs in Windows' camera service, as LocalService in session 0
//! (the repository's `AGENTS.md`). Only a process in session 0, or one with
//! `SeCreateGlobalPrivilege`, can make an object in the global namespace,
//! which the app, in the user's session, has no other way to share with it;
//! any process can open one its security allows. So the source makes them:
//! a section of the paging file and an event,
//! `Global\<namespace>.<LAYOUT>.<SID>.<ID>` and `....Frame` ([`Names`]), for
//! one camera ([`crate::Camera::id`]) of the user whose app made it (the
//! SID comes in the camera's attributes, [`crate::attributes::USER_SID`]),
//! and allows them to the system, LocalService and that user only. Prior
//! art for the arrangement: DeskCam and VL.Video.VirtualCamera (the
//! repository's `AGENTS.md`).
//!
//! The section is a header and three slots of one NV12 picture each, of the
//! camera's [`Format`]. The app writes into the slot after the latest, under
//! a sequence lock (odd while it writes, even when done), then makes it the
//! latest and sets the event; the source copies the latest, and checks the
//! sequence again for a torn copy. No lock is shared: a writer that dies
//! leaves nothing held. The source reads only the latest picture's number
//! and the slots' sequences from the section, never its sizes: the user may
//! write the header too.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree, WAIT_OBJECT_0};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, ConvertStringSidToSidW,
    SDDL_REVISION_1,
};
use windows::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP, FILE_MAP_READ, FILE_MAP_WRITE, MEMORY_BASIC_INFORMATION, MEMORY_MAPPED_VIEW_ADDRESS,
    MapViewOfFile, OpenFileMappingW, PAGE_READWRITE, UnmapViewOfFile, VirtualQuery,
};
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::System::Threading::{
    CreateEventW, EVENT_MODIFY_STATE, GetCurrentProcess, OpenEventW, OpenProcessToken, SetEvent, WaitForSingleObject,
};
use windows::core::{HSTRING, PWSTR};

use crate::{Format, Identity};

/// The section's layout, which its names carry: a source and an app of
/// different layouts never open each other's.
pub const LAYOUT: u32 = 2;
const MAGIC: u32 = u32::from_le_bytes(*b"WVC2");
const SLOTS: usize = 3;
/// The header's and each slot header's bytes: a cache line.
const LINE: usize = 64;

/// How long after its last picture a writer is taken to have gone.
pub const STALE_MS: u64 = 2_000;

#[repr(C)]
struct Header {
    /// [`MAGIC`] once the rest is set up, by the source that made it.
    magic: AtomicU32,
    width: u32,
    height: u32,
    slots: u32,
    rate_numerator: u32,
    rate_denominator: u32,
    /// The latest whole picture's number, from 1; 0 before the first.
    latest: AtomicU64,
    /// When the latest was written (`GetTickCount64`).
    written_at: AtomicU64,
    /// When the source last read one, for the writer's information.
    read_at: AtomicU64,
}

const _: () = assert!(size_of::<Header>() <= LINE);

/// Where things are in a section of one format.
#[derive(Clone, Copy, Debug)]
struct Layout {
    /// One picture's bytes.
    frame: usize,
    /// From one slot to the next: its header and its picture, to a line.
    slot: usize,
    /// The whole section's bytes.
    section: usize,
}

impl Layout {
    fn of(format: &Format) -> Self {
        let frame = format.frame_size();
        let slot = LINE + frame.next_multiple_of(LINE);
        Self { frame, slot, section: LINE + SLOTS * slot }
    }
}

/// The names of one camera's section and event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Names {
    pub section: String,
    pub event: String,
}

impl Names {
    /// The camera `id` of the user `sid`, for the app `identity`, in the
    /// global namespace.
    pub fn new(identity: &Identity, sid: &str, id: &str) -> Result<Self, String> {
        Self::with_prefix(r"Global\", identity, sid, id)
    }

    /// Under another prefix (`Local\`, for tests in one process).
    pub fn with_prefix(prefix: &str, identity: &Identity, sid: &str, id: &str) -> Result<Self, String> {
        let namespace = identity.namespace;
        if namespace.is_empty() || !namespace.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)) {
            return Err(format!("{namespace:?}: a namespace is letters, digits, `.`, `_` and `-`"));
        }
        if !sid.starts_with("S-") || !sid[2..].chars().all(|c| c.is_ascii_digit() || c == '-') {
            return Err(format!("{sid:?} isn't a SID"));
        }
        check_id(id)?;
        let section = format!("{prefix}{namespace}.{LAYOUT}.{sid}.{id}");
        Ok(Self { event: format!("{section}.Frame"), section })
    }
}

/// Whether `id` can be a camera's ([`crate::Camera::id`]).
pub fn check_id(id: &str) -> Result<(), String> {
    if id.is_empty() || id.len() > 32 || !id.chars().all(|c| c.is_ascii_alphanumeric() || "_-".contains(c)) {
        return Err(format!("{id:?}: a camera's ID is letters, digits, `_` and `-`, up to 32"));
    }
    Ok(())
}

/// The section, mapped, and the event.
struct Shared {
    section: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    event: HANDLE,
    layout: Layout,
}

// SAFETY: the handles and the view are the process's, usable from any
// thread; the memory is accessed through atomics and the sequence lock.
unsafe impl Send for Shared {}

impl Shared {
    fn header(&self) -> &Header {
        // SAFETY: the view starts with the header, mapped for the view's life.
        unsafe { &*self.view.Value.cast::<Header>() }
    }

    /// Slot `n`: its sequence word and its picture.
    fn slot(&self, n: usize) -> (&AtomicU64, *mut u8) {
        let base = self.view.Value.cast::<u8>();
        // SAFETY: inside the section, whose size has every slot: the reader
        // mapped its own layout's size, and the writer checked the view's.
        unsafe {
            let slot = base.add(LINE + n % SLOTS * self.layout.slot);
            (&*slot.cast::<AtomicU64>(), slot.add(LINE))
        }
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        unsafe {
            let _ = UnmapViewOfFile(self.view);
            let _ = CloseHandle(self.event);
            let _ = CloseHandle(self.section);
        }
    }
}

/// The media source's end: makes the section and the event, and reads.
pub struct Reader {
    shared: Shared,
    /// The number of the picture last copied.
    copied: u64,
}

impl Reader {
    /// Makes the section and event for a camera of `format`, allowed to
    /// `sid` (or opens them, if they exist already: a writer may be holding
    /// them, or another source of the same camera).
    pub fn create(names: &Names, sid: &str, format: &Format) -> Result<Self, String> {
        format.check()?;
        // In the security descriptor's text: a SID, and only one, as
        // Windows itself writes it.
        if canonical_sid(sid)? != sid {
            return Err(format!("{sid:?} isn't a SID as Windows writes one"));
        }
        let layout = Layout::of(format);
        // Protected: the system and LocalService everything, the user read
        // and write, and nobody else.
        let sddl = HSTRING::from(format!("D:P(A;;GA;;;SY)(A;;GA;;;LS)(A;;GRGW;;;{sid})"));
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(&sddl, SDDL_REVISION_1, &mut descriptor, None) }
            .map_err(|e| format!("the security descriptor for {sid}: {e}"))?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: false.into(),
        };
        let made = (|| {
            let size = layout.section as u64;
            let section = unsafe {
                CreateFileMappingW(
                    HANDLE(-1isize as _),
                    Some(&attributes),
                    PAGE_READWRITE,
                    (size >> 32) as u32,
                    size as u32,
                    &HSTRING::from(&names.section),
                )
            }
            .map_err(|e| format!("{}: {e}", names.section))?;
            let event = match unsafe { CreateEventW(Some(&attributes), false, false, &HSTRING::from(&names.event)) } {
                Ok(event) => event,
                Err(e) => {
                    unsafe { CloseHandle(section) }.ok();
                    return Err(format!("{}: {e}", names.event));
                }
            };
            // One that exists already but is smaller fails here.
            map(section, event, FILE_MAP_READ | FILE_MAP_WRITE, layout)
        })();
        unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
        let shared = made?;
        // A new section is zeroes; one already held is set up.
        if shared.header().magic.load(Ordering::Acquire) == 0 {
            let header = shared.view.Value.cast::<Header>();
            // SAFETY: inside the view; nobody else writes these fields: only
            // a reader sets them up, and the writer waits for the magic.
            unsafe {
                (&raw mut (*header).width).write(format.width);
                (&raw mut (*header).height).write(format.height);
                (&raw mut (*header).slots).write(SLOTS as u32);
                (&raw mut (*header).rate_numerator).write(format.rate.0);
                (&raw mut (*header).rate_denominator).write(format.rate.1);
            }
            shared.header().magic.store(MAGIC, Ordering::Release);
        } else if header_format(shared.header()) != Some(*format) {
            return Err(format!("{} holds another camera's format", names.section));
        }
        Ok(Self { shared, copied: 0 })
    }

    /// Waits up to `ms` for a picture to be written.
    pub fn wait(&self, ms: u32) -> bool {
        let woken = unsafe { WaitForSingleObject(self.shared.event, ms) };
        woken == WAIT_OBJECT_0
    }

    /// Whether a writer has written within [`STALE_MS`].
    pub fn writer_present(&self) -> bool {
        let at = self.shared.header().written_at.load(Ordering::Acquire);
        at != 0 && unsafe { GetTickCount64() }.saturating_sub(at) < STALE_MS
    }

    /// Copies the latest picture into `out` (a picture's bytes, of the
    /// format it was made for), if there's one newer than the last copied.
    /// Its number, or `None`.
    pub fn copy_latest(&mut self, out: &mut [u8]) -> Option<u64> {
        let frame = self.shared.layout.frame;
        let header = self.shared.header();
        let latest = header.latest.load(Ordering::Acquire);
        if latest == 0 || latest == self.copied || out.len() < frame {
            return None;
        }
        let (sequence, data) = self.shared.slot((latest % SLOTS as u64) as usize);
        let before = sequence.load(Ordering::Acquire);
        if before != latest.wrapping_mul(2) {
            return None;
        }
        // SAFETY: the slot holds a picture's bytes; a write racing this copy
        // is caught by the sequence check after it, and the copy discarded.
        unsafe { std::ptr::copy_nonoverlapping(data, out.as_mut_ptr(), frame) };
        std::sync::atomic::fence(Ordering::Acquire);
        if sequence.load(Ordering::Relaxed) != before {
            return None;
        }
        self.copied = latest;
        header.read_at.store(unsafe { GetTickCount64() }, Ordering::Release);
        Some(latest)
    }
}

/// The format a header says, if it says one a camera can have.
fn header_format(header: &Header) -> Option<Format> {
    if header.magic.load(Ordering::Acquire) != MAGIC || header.slots != SLOTS as u32 {
        return None;
    }
    let format =
        Format { width: header.width, height: header.height, rate: (header.rate_numerator, header.rate_denominator) };
    format.check().is_ok().then_some(format)
}

/// The app's end: opens the section and the event, and writes.
pub struct Writer {
    shared: Shared,
    format: Format,
}

impl Writer {
    /// Opens a camera's section and event: `None` while they don't exist,
    /// which is until an app first starts the camera.
    pub fn open(names: &Names) -> Result<Option<Self>, String> {
        let section = match unsafe {
            OpenFileMappingW((FILE_MAP_READ | FILE_MAP_WRITE).0, false, &HSTRING::from(&names.section))
        } {
            Ok(section) => section,
            Err(e) if e.code() == windows::Win32::Foundation::ERROR_FILE_NOT_FOUND.to_hresult() => return Ok(None),
            Err(e) => return Err(format!("{}: {e}", names.section)),
        };
        let event = match unsafe { OpenEventW(EVENT_MODIFY_STATE, false, &HSTRING::from(&names.event)) } {
            Ok(event) => event,
            Err(e) => {
                unsafe { CloseHandle(section) }.ok();
                return Err(format!("{}: {e}", names.event));
            }
        };
        // All of it, whatever its size: the header says the format, and the
        // view's size is checked against it.
        let unknown = Layout { frame: 0, slot: 0, section: 0 };
        let mut shared = map(section, event, FILE_MAP_READ | FILE_MAP_WRITE, unknown)?;
        let format = header_format(shared.header())
            .ok_or_else(|| format!("{} isn't a camera section this win-vcam knows", names.section))?;
        let layout = Layout::of(&format);
        let mut region = MEMORY_BASIC_INFORMATION::default();
        let queried =
            unsafe { VirtualQuery(Some(shared.view.Value), &mut region, size_of::<MEMORY_BASIC_INFORMATION>()) };
        if queried == 0 || region.RegionSize < layout.section {
            return Err(format!("{} is smaller than its format", names.section));
        }
        shared.layout = layout;
        Ok(Some(Self { shared, format }))
    }

    /// The camera's format, which every picture is made to fit.
    pub fn format(&self) -> Format {
        self.format
    }

    /// Says the writer is still here, without a picture: the source goes on
    /// showing its last, where after [`STALE_MS`] it would show black.
    pub fn keep_alive(&mut self) {
        self.shared.header().written_at.store(unsafe { GetTickCount64() }, Ordering::Release);
    }

    /// Writes one picture, NV12 `width` by `height`: as it is if it's the
    /// camera's size, else centered on black, cut to fit.
    pub fn write(&mut self, width: u32, height: u32, nv12: &[u8]) {
        let frame = self.shared.layout.frame;
        let header = self.shared.header();
        let number = header.latest.load(Ordering::Acquire) + 1;
        let (sequence, data) = self.shared.slot((number % SLOTS as u64) as usize);
        sequence.store(number.wrapping_mul(2).wrapping_sub(1), Ordering::Release);
        std::sync::atomic::fence(Ordering::Release);
        // SAFETY: the slot holds a picture's bytes, which this writer alone
        // writes, and a reader copying it sees the odd sequence.
        let slot = unsafe { std::slice::from_raw_parts_mut(data, frame) };
        fit(&self.format, width, height, nv12, slot);
        sequence.store(number.wrapping_mul(2), Ordering::Release);
        header.latest.store(number, Ordering::Release);
        header.written_at.store(unsafe { GetTickCount64() }, Ordering::Release);
        let _ = unsafe { SetEvent(self.shared.event) };
    }

    /// When the source last took a picture (`GetTickCount64`), if ever.
    pub fn read_at(&self) -> Option<u64> {
        Some(self.shared.header().read_at.load(Ordering::Acquire)).filter(|&t| t != 0)
    }
}

/// Maps `layout.section` bytes of the section, or all of it at 0.
fn map(section: HANDLE, event: HANDLE, access: FILE_MAP, layout: Layout) -> Result<Shared, String> {
    let view = unsafe { MapViewOfFile(section, access, 0, 0, layout.section) };
    if view.Value.is_null() {
        let e = windows::core::Error::from_thread();
        unsafe {
            let _ = CloseHandle(event);
            let _ = CloseHandle(section);
        }
        return Err(format!("mapping the camera's section: {e}"));
    }
    Ok(Shared { section, view, event, layout })
}

/// Black, in NV12's limited range: luma 16, chroma 128.
pub fn black(format: &Format, out: &mut [u8]) {
    let luma = format.width as usize * format.height as usize;
    out[..luma].fill(16);
    out[luma..format.frame_size()].fill(128);
}

/// A picture `width` by `height` into one of `format`: centered, on black
/// where it's smaller, cut where it's larger.
pub fn fit(format: &Format, width: u32, height: u32, nv12: &[u8], out: &mut [u8]) {
    let (w, h) = (width as usize & !1, height as usize & !1);
    if nv12.len() < width as usize * height as usize * 3 / 2 {
        return black(format, out);
    }
    let (cw, ch, frame) = (format.width as usize, format.height as usize, format.frame_size());
    if (w, h) == (cw, ch) && nv12.len() >= frame {
        out[..frame].copy_from_slice(&nv12[..frame]);
        return;
    }
    black(format, out);
    // The overlap, and where it starts in each, on even rows and columns.
    let (copy_w, copy_h) = (w.min(cw), h.min(ch));
    let (from_x, to_x) = (((w - copy_w) / 2) & !1, ((cw - copy_w) / 2) & !1);
    let (from_y, to_y) = (((h - copy_h) / 2) & !1, ((ch - copy_h) / 2) & !1);
    let stride_in = width as usize;
    for row in 0..copy_h {
        let src = (from_y + row) * stride_in + from_x;
        let dst = (to_y + row) * cw + to_x;
        out[dst..dst + copy_w].copy_from_slice(&nv12[src..src + copy_w]);
    }
    let (chroma_in, chroma_out) = (stride_in * height as usize, cw * ch);
    for row in 0..copy_h / 2 {
        let src = chroma_in + (from_y / 2 + row) * stride_in + from_x;
        let dst = chroma_out + (to_y / 2 + row) * cw + to_x;
        out[dst..dst + copy_w].copy_from_slice(&nv12[src..src + copy_w]);
    }
}

/// This process's user's SID, as a string (`S-1-5-21-...`).
pub fn current_user_sid() -> Result<String, String> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
        .map_err(|e| format!("OpenProcessToken: {e}"))?;
    let result = (|| {
        let mut length = 0u32;
        let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut length) };
        let mut buffer = vec![0u64; (length as usize).div_ceil(8)];
        unsafe { GetTokenInformation(token, TokenUser, Some(buffer.as_mut_ptr().cast()), length, &mut length) }
            .map_err(|e| format!("GetTokenInformation: {e}"))?;
        // SAFETY: the buffer holds a TOKEN_USER, aligned.
        let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
        sid_string(user.User.Sid)
    })();
    unsafe { CloseHandle(token) }.ok();
    result
}

/// A SID's string, as Windows writes it.
fn sid_string(sid: PSID) -> Result<String, String> {
    let mut text = PWSTR::null();
    unsafe { ConvertSidToStringSidW(sid, &mut text) }.map_err(|e| format!("ConvertSidToStringSidW: {e}"))?;
    let string = unsafe { text.to_string() }.map_err(|e| e.to_string());
    unsafe { LocalFree(Some(HLOCAL(text.0.cast()))) };
    string
}

/// A SID's string as Windows writes it, from one it reads: `S-1-...` as it
/// is, and an alias such as `WD` (everyone) as the SID it stands for.
fn canonical_sid(sid: &str) -> Result<String, String> {
    let mut parsed = PSID::default();
    unsafe { ConvertStringSidToSidW(&HSTRING::from(sid), &mut parsed) }.map_err(|e| format!("{sid:?}: {e}"))?;
    let string = sid_string(parsed);
    unsafe { LocalFree(Some(HLOCAL(parsed.0))) };
    string
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDENTITY: Identity =
        Identity { clsid: windows::core::GUID::zeroed(), name: "win-vcam's tests", namespace: "WinVcam.Tests" };
    const HD: Format = Format { width: 1920, height: 1080, rate: (60000, 1001) };

    fn names(test: &str) -> Names {
        let sid = current_user_sid().unwrap();
        Names::with_prefix(r"Local\", &IDENTITY, &sid, &format!("{test}-{}", std::process::id())).unwrap()
    }

    #[test]
    fn a_picture_goes_from_writer_to_reader() {
        let sid = current_user_sid().unwrap();
        assert!(sid.starts_with("S-1-"), "{sid}");
        let names = names("through");
        assert!(Writer::open(&names).unwrap().is_none(), "nothing until the source makes it");
        let mut reader = Reader::create(&names, &sid, &HD).unwrap();
        let mut writer = Writer::open(&names).unwrap().expect("the source made it");
        assert_eq!(writer.format(), HD, "from the header");
        let mut out = vec![0u8; HD.frame_size()];
        assert_eq!(reader.copy_latest(&mut out), None, "no picture yet");
        assert!(!reader.writer_present());
        let picture: Vec<u8> = (0..HD.frame_size()).map(|i| (i % 251) as u8).collect();
        writer.write(HD.width, HD.height, &picture);
        assert!(reader.wait(0), "the event is set");
        assert_eq!(reader.copy_latest(&mut out), Some(1));
        assert!(out == picture);
        assert!(reader.writer_present());
        assert!(writer.read_at().is_some());
        assert_eq!(reader.copy_latest(&mut out), None, "nothing newer");
        for _ in 0..4 {
            writer.write(HD.width, HD.height, &picture);
        }
        assert_eq!(reader.copy_latest(&mut out), Some(5), "the latest, past the slots' wrap");
        // Its last picture long ago, then kept alive without a new one: the
        // source keeps showing the last.
        writer.shared.header().written_at.store(1, Ordering::Release);
        assert!(!reader.writer_present(), "stale");
        writer.keep_alive();
        assert!(reader.writer_present(), "kept alive");
        assert_eq!(reader.copy_latest(&mut out), None, "with nothing new to copy");
    }

    /// The writer takes the format from the section. (A second source of the
    /// same camera, which opens the section rather than making it, can't be
    /// tried here: it asks for all access, which the section allows
    /// LocalService, and the user, as this test runs, only reads and writes.)
    #[test]
    fn the_section_says_its_format() {
        let sid = current_user_sid().unwrap();
        let names = names("format");
        let small = Format { width: 64, height: 36, rate: (30, 1) };
        let reader = Reader::create(&names, &sid, &small).unwrap();
        assert_eq!(header_format(reader.shared.header()), Some(small));
        let mut writer = Writer::open(&names).unwrap().unwrap();
        assert_eq!(writer.format(), small);
        assert_eq!(writer.shared.layout.section, 64 + 3 * (64 + 3456));
        // A larger picture is cut to fit.
        writer.write(HD.width, HD.height, &vec![200; HD.frame_size()]);
    }

    #[test]
    fn only_a_sid_as_windows_writes_one_is_allowed() {
        let sid = current_user_sid().unwrap();
        let names = names("sid");
        let small = Format { width: 64, height: 36, rate: (30, 1) };
        for bad in ["WD", "S-1-1-0)(A;;GA;;;WD", "s-1-1-0", "S-1-01-0"] {
            assert!(Reader::create(&names, bad, &small).is_err(), "{bad}");
        }
        assert!(Reader::create(&names, &sid, &small).is_ok(), "made, none of the above having made it");
    }

    #[test]
    fn names_stay_in_their_namespace() {
        let sid = current_user_sid().unwrap();
        for (namespace, id) in [("WinVcam", r"a\b"), ("WinVcam", ""), ("Win\\Vcam", "1"), ("", "1")] {
            let identity = Identity { namespace, ..IDENTITY };
            assert!(Names::new(&identity, &sid, id).is_err(), "{namespace:?} {id:?}");
        }
        assert!(Names::new(&IDENTITY, r"S-1-5\x", "1").is_err());
        let names = Names::new(&IDENTITY, "S-1-5-21-1-2-3-1001", "cam_1").unwrap();
        assert_eq!(names.section, r"Global\WinVcam.Tests.2.S-1-5-21-1-2-3-1001.cam_1");
        assert_eq!(names.event, r"Global\WinVcam.Tests.2.S-1-5-21-1-2-3-1001.cam_1.Frame");
    }

    #[test]
    fn a_smaller_picture_is_centered_on_black() {
        let (w, h) = (4u32, 2u32);
        // Luma 200, chroma (90, 240).
        let small: Vec<u8> = [vec![200; 8], vec![90, 240, 90, 240]].concat();
        let mut out = vec![0u8; HD.frame_size()];
        fit(&HD, w, h, &small, &mut out);
        let (cw, ch) = (HD.width as usize, HD.height as usize);
        // On even rows and columns, for the chroma's.
        let (x, y) = (((cw - 4) / 2) & !1, ((ch - 2) / 2) & !1);
        assert_eq!(out[0], 16, "black around it");
        assert_eq!(&out[y * cw + x..y * cw + x + 4], &[200; 4]);
        assert_eq!(&out[(y + 1) * cw + x..(y + 1) * cw + x + 4], &[200; 4]);
        let chroma = cw * ch + (y / 2) * cw + x;
        assert_eq!(&out[chroma..chroma + 4], &[90, 240, 90, 240]);
        assert_eq!(out[cw * ch], 128);
    }
}
