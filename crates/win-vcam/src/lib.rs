//! A Windows 11 virtual camera, the app's side (the repository's `AGENTS.md`
//! says how the pieces fit):
//!
//! - [`Identity`]: the app's media source, the DLL Windows' camera service
//!   loads, which exports `win-vcam-source` under the app's own COM class;
//! - [`VirtualCamera`]: making a camera, as a [`Camera`] says;
//! - [`frames`]: the shared memory that carries its pictures from the app to
//!   the source.

pub mod frames;

use std::sync::mpsc;
use std::thread::JoinHandle;

use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFVirtualCamera, MF_VERSION, MFSTARTUP_NOSOCKET, MFStartup, MFVirtualCameraAccess,
    MFVirtualCameraAccess_CurrentUser, MFVirtualCameraLifetime, MFVirtualCameraLifetime_Session, MFVirtualCameraType,
    MFVirtualCameraType_SoftwareCameraSource,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::core::{GUID, HRESULT, HSTRING, PCWSTR, PWSTR, s, w};

use frames::Names;

/// An app's media source: the COM class its DLL registers, and the
/// namespace of its cameras' shared memory. Its DLL and the app share one,
/// each built with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Identity {
    /// The DLL's COM class, which the app's cameras name.
    pub clsid: GUID,
    /// The class's name, as its registration gives it.
    pub name: &'static str,
    /// The first part of its cameras' shared memory's names: the app's own,
    /// so that no two apps' cameras share one. Letters, digits, `.`, `_`
    /// and `-`.
    pub namespace: &'static str,
}

impl Identity {
    /// The CLSID as the registry and `MFCreateVirtualCamera` write it.
    pub fn clsid_string(&self) -> String {
        format!("{{{:?}}}", self.clsid)
    }

    /// The class's key under `HKEY_LOCAL_MACHINE`, where the camera service
    /// reads it: it reads no user's classes. Its default value is
    /// [`Self::name`].
    pub fn class_key(&self) -> String {
        format!(r"Software\Classes\CLSID\{}", self.clsid_string())
    }

    /// The class's server's key, whose default value is the DLL's path, and
    /// whose `ThreadingModel` is [`THREADING_MODEL`].
    pub fn server_key(&self) -> String {
        format!(r"{}\InprocServer32", self.class_key())
    }
}

/// The server's threading model: either apartment, free-threaded or not.
pub const THREADING_MODEL: &str = "Both";

/// A camera's pictures: NV12, `width` by `height`, `rate.0 / rate.1` a
/// second, in BT.709's colors and limited range, as HD video is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    pub width: u32,
    pub height: u32,
    /// Pictures a second, as a numerator and a denominator: `(30, 1)`, or
    /// `(60000, 1001)` for 59.94.
    pub rate: (u32, u32),
}

/// The largest picture, either way: a bound on the shared memory.
const MAX_SIDE: u32 = 8192;
/// The fastest rate, a second.
const MAX_RATE: u32 = 240;

impl Format {
    /// Whether it's one a camera can have: a size even both ways, up to
    /// 8192, and a rate from 1 to 240 a second.
    pub fn check(&self) -> Result<(), String> {
        let (width, height) = (self.width, self.height);
        if width == 0 || height == 0 || width % 2 != 0 || height % 2 != 0 || width > MAX_SIDE || height > MAX_SIDE {
            return Err(format!("{width}x{height}: NV12 needs an even size, up to {MAX_SIDE}"));
        }
        let (numerator, denominator) = self.rate;
        if denominator == 0 || numerator < denominator || numerator / denominator > MAX_RATE {
            return Err(format!("{numerator}/{denominator} a second: from 1 to {MAX_RATE}"));
        }
        Ok(())
    }

    /// One picture's bytes.
    pub fn frame_size(&self) -> usize {
        self.width as usize * self.height as usize * 3 / 2
    }

    /// One picture's length, in Media Foundation's 100 ns units, rounded.
    pub fn picture(&self) -> i64 {
        let (numerator, denominator) = (i64::from(self.rate.0), i64::from(self.rate.1));
        (10_000_000 * denominator + numerator / 2) / numerator
    }
}

/// Two numbers as Media Foundation packs a size or a ratio in a UINT64.
fn pack(high: u32, low: u32) -> u64 {
    (u64::from(high) << 32) | u64::from(low)
}

fn unpack(both: u64) -> (u32, u32) {
    ((both >> 32) as u32, both as u32)
}

/// A camera: its name, as apps list it; its ID among the app's cameras,
/// which names its shared memory; and its pictures.
#[derive(Clone, Copy, Debug)]
pub struct Camera<'a> {
    /// What apps list it as. DirectShow apps see ` (Windows Virtual
    /// Camera)` after it: Windows adds that.
    pub name: &'a str,
    /// Letters, digits, `_` and `-`, up to 32: one for each of the app's
    /// cameras at a time.
    pub id: &'a str,
    pub format: Format,
}

/// The camera's attributes that this library sets and its source reads.
/// Each GUID was made for its attribute (`USER_SID` for Koala's camera,
/// 2026-11-21; the rest with PowerShell 7.6.11's `[guid]::NewGuid()`,
/// 2026-12-10).
pub mod attributes {
    use windows::core::GUID;

    /// The user whose app feeds the camera: their SID, a string. The source
    /// allows the camera's shared memory to that user alone.
    pub const USER_SID: GUID = GUID::from_u128(0x0cc9895d_fee0_48d7_939a_b1ccb06b0d3d);
    /// The camera's ID among the app's cameras ([`crate::Camera::id`]), a
    /// string.
    pub const CAMERA_ID: GUID = GUID::from_u128(0x74468918_8df9_401c_af2e_30897d7cfc3d);
    /// Its pictures' size, a UINT64: the width in the high 32 bits, the
    /// height in the low, as `MF_MT_FRAME_SIZE` packs them.
    pub const FRAME_SIZE: GUID = GUID::from_u128(0xff47502e_871a_4b3e_a9a8_fad1b25bc926);
    /// Its pictures' rate, a UINT64: the numerator in the high 32 bits, the
    /// denominator in the low, as `MF_MT_FRAME_RATE` packs them.
    pub const FRAME_RATE: GUID = GUID::from_u128(0x37fddd8d_2469_4d9c_b651_e3d21e6ecc17);
}

/// What a camera's attributes tell its source: whose it is, which, and
/// its pictures.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CameraAttributes {
    /// The user's SID, as a string.
    pub user: String,
    pub id: String,
    pub format: Format,
}

impl CameraAttributes {
    /// Sets them on a camera, or an attribute store.
    pub fn set(&self, store: &IMFAttributes) -> windows::core::Result<()> {
        let format = self.format;
        unsafe {
            store.SetString(&attributes::USER_SID, &HSTRING::from(&self.user))?;
            store.SetString(&attributes::CAMERA_ID, &HSTRING::from(&self.id))?;
            store.SetUINT64(&attributes::FRAME_SIZE, pack(format.width, format.height))?;
            store.SetUINT64(&attributes::FRAME_RATE, pack(format.rate.0, format.rate.1))
        }
    }

    /// Reads them from a camera's attributes: every one there, and each one
    /// valid.
    pub fn get(store: &IMFAttributes) -> Result<Self, String> {
        let user = string(store, &attributes::USER_SID).ok_or("the camera names no user")?;
        let id = string(store, &attributes::CAMERA_ID).ok_or("the camera has no ID")?;
        let size =
            unsafe { store.GetUINT64(&attributes::FRAME_SIZE) }.map_err(|e| format!("the camera's size: {e}"))?;
        let rate =
            unsafe { store.GetUINT64(&attributes::FRAME_RATE) }.map_err(|e| format!("the camera's rate: {e}"))?;
        let ((width, height), rate) = (unpack(size), unpack(rate));
        let format = Format { width, height, rate };
        format.check()?;
        frames::check_id(&id)?;
        Ok(Self { user, id, format })
    }
}

/// A string attribute, if it's there.
fn string(store: &IMFAttributes, key: &GUID) -> Option<String> {
    let (mut text, mut length) = (PWSTR::null(), 0u32);
    unsafe { store.GetAllocatedString(key, &mut text, &mut length) }.ok()?;
    let value = unsafe { text.to_string() }.ok();
    unsafe { CoTaskMemFree(Some(text.0 as *const _)) };
    value
}

type CreateVirtualCamera = unsafe extern "system" fn(
    MFVirtualCameraType,
    MFVirtualCameraLifetime,
    MFVirtualCameraAccess,
    PCWSTR,
    PCWSTR,
    *const GUID,
    u32,
    *mut Option<IMFVirtualCamera>,
) -> HRESULT;

/// A camera, made for this user, for as long as this lives (a session
/// camera: Windows removes it when it's dropped, or when the app ends). Its
/// object lives on a thread of its own, in the multithreaded apartment,
/// whatever the caller's thread is.
pub struct VirtualCamera {
    names: Names,
    stop: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl VirtualCamera {
    /// Makes the camera and starts it. `configure` sets attributes of the
    /// app's own on it first, which its source's hooks can read
    /// (`win-vcam-source`'s `App`). Fails where Windows is older than
    /// Windows 11 (no `MFCreateVirtualCamera`), where the app's media source
    /// isn't registered, or where the user doesn't allow apps the camera.
    pub fn start(
        identity: &Identity,
        camera: &Camera,
        configure: impl FnOnce(&IMFAttributes) -> windows::core::Result<()> + Send + 'static,
    ) -> Result<Self, String> {
        let user = frames::current_user_sid()?;
        let attributes = CameraAttributes { user, id: camera.id.to_owned(), format: camera.format };
        attributes.format.check()?;
        let names = Names::new(identity, &attributes.user, &attributes.id)?;
        let (name, clsid) = (camera.name.to_owned(), identity.clsid_string());
        let (started_tx, started_rx) = mpsc::channel();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let thread = std::thread::Builder::new()
            .name("virtual camera".into())
            .spawn(move || {
                let camera = match make(&name, &clsid, &attributes, configure) {
                    Ok(camera) => {
                        let _ = started_tx.send(Ok(()));
                        camera
                    }
                    Err(e) => return drop(started_tx.send(Err(e))),
                };
                // Until dropped, or the process ends.
                let _ = stop_rx.recv();
                let _ = unsafe { camera.Shutdown() };
            })
            .map_err(|e| e.to_string())?;
        match started_rx.recv() {
            Ok(Ok(())) => Ok(Self { names, stop: Some(stop_tx), thread: Some(thread) }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => Err("the virtual camera's thread ended".into()),
        }
    }

    /// The names of its shared memory, for a [`frames::Writer`].
    pub fn names(&self) -> &Names {
        &self.names
    }
}

impl Drop for VirtualCamera {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn make(
    name: &str,
    clsid: &str,
    attributes: &CameraAttributes,
    configure: impl FnOnce(&IMFAttributes) -> windows::core::Result<()>,
) -> Result<IMFVirtualCamera, String> {
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }.map_err(|e| format!("MFStartup: {e}"))?;
    // Looked up, not linked: an app may still start on Windows 10, which
    // has no virtual cameras.
    let library = unsafe { LoadLibraryW(w!("mfsensorgroup.dll")) }
        .map_err(|e| format!("no virtual cameras on this Windows (mfsensorgroup.dll: {e})"))?;
    let create = unsafe { GetProcAddress(library, s!("MFCreateVirtualCamera")) }
        .ok_or("no virtual cameras on this Windows (MFCreateVirtualCamera)")?;
    // SAFETY: MFCreateVirtualCamera's signature (mfvirtualcamera.h).
    let create: CreateVirtualCamera = unsafe { std::mem::transmute(create) };
    let (name, clsid) = (HSTRING::from(name), HSTRING::from(clsid));
    let mut camera = None;
    unsafe {
        create(
            MFVirtualCameraType_SoftwareCameraSource,
            MFVirtualCameraLifetime_Session,
            MFVirtualCameraAccess_CurrentUser,
            PCWSTR(name.as_ptr()),
            PCWSTR(clsid.as_ptr()),
            std::ptr::null(),
            0,
            &mut camera,
        )
    }
    .ok()
    .map_err(|e| format!("MFCreateVirtualCamera: {e}"))?;
    let camera = camera.ok_or("MFCreateVirtualCamera gave no camera")?;
    attributes.set(&camera).map_err(|e| format!("the camera's attributes: {e}"))?;
    configure(&camera).map_err(|e| format!("the app's attributes for the camera: {e}"))?;
    // E_ACCESSDENIED here: the camera service can't read the source's DLL,
    // or the user doesn't allow apps the camera (Settings > Privacy).
    unsafe { camera.Start(None) }.map_err(|e| format!("starting the camera: {e}"))?;
    Ok(camera)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_lasts_its_rate() {
        let format = Format { width: 1920, height: 1080, rate: (60000, 1001) };
        assert_eq!(format.picture(), 166_833, "vMix's FrameRate for 59.94");
        assert_eq!(Format { rate: (30, 1), ..format }.picture(), 333_333);
        assert_eq!(format.frame_size(), 3_110_400);
    }

    #[test]
    fn only_a_format_a_camera_can_have_passes() {
        let good = Format { width: 1920, height: 1080, rate: (60000, 1001) };
        assert!(good.check().is_ok());
        for bad in [
            Format { width: 1921, ..good },
            Format { height: 0, ..good },
            Format { width: MAX_SIDE + 2, ..good },
            Format { rate: (30, 0), ..good },
            Format { rate: (1, 2), ..good },
            Format { rate: (241, 1), ..good },
        ] {
            assert!(bad.check().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_attributes_go_through_a_store() {
        let store = {
            let mut store = None;
            unsafe { windows::Win32::Media::MediaFoundation::MFCreateAttributes(&mut store, 4) }.unwrap();
            store.unwrap()
        };
        let attributes = CameraAttributes {
            user: "S-1-5-21-1-2-3-1001".into(),
            id: "cam-1".into(),
            format: Format { width: 1280, height: 720, rate: (60000, 1001) },
        };
        assert!(CameraAttributes::get(&store).is_err(), "none set");
        attributes.set(&store).unwrap();
        assert_eq!(CameraAttributes::get(&store).unwrap(), attributes);
        unsafe { store.SetString(&attributes::CAMERA_ID, &HSTRING::from(r"a\b")) }.unwrap();
        assert!(CameraAttributes::get(&store).is_err(), "an ID that would leave the namespace");
    }

    #[test]
    fn the_registry_keys_name_the_class() {
        let identity =
            Identity { clsid: GUID::from_u128(0x08227305_3597_4cca_b439_905a2395c9ef), name: "", namespace: "" };
        assert_eq!(identity.clsid_string(), "{08227305-3597-4CCA-B439-905A2395C9EF}");
        assert_eq!(
            identity.server_key(),
            r"Software\Classes\CLSID\{08227305-3597-4CCA-B439-905A2395C9EF}\InprocServer32"
        );
    }
}
