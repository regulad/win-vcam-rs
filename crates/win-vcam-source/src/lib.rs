//! A Windows 11 virtual camera's media source, which an app's own DLL
//! exports with [`export!`] (the repository's `AGENTS.md` says how the
//! pieces fit).
//!
//! Windows' camera service, the Frame Server, loads the DLL as the app's
//! COM class ([`win_vcam::Identity::clsid`]) when an app opens a camera the
//! app made (and its monitor loads it when the camera is made), as
//! LocalService in session 0. The app's own process loads it too, and makes
//! a source, as it starts the camera (Koala's, 2026-11-21: its log was then
//! in the user's temporary directory). It runs there, not in the app: what
//! it has from the app comes through the camera's attributes
//! ([`win_vcam::CameraAttributes`]) and the shared memory
//! [`win_vcam::frames`] describes. `regsvr32` registers it, under
//! `HKEY_LOCAL_MACHINE` (the service reads no user's classes):
//! Administrator rights, once.
//!
//! Each camera's source offers one stream, of the camera's
//! [`win_vcam::Format`] ([`stream`]). Its pictures are the app's latest;
//! black while the app sends none.
//!
//! The contract the camera service holds a source to is Microsoft's "Frame
//! Server Custom Media Source". Prior art, both MIT, followed for it:
//! Microsoft's Windows-Camera `Samples/VirtualCamera` (`SimpleMediaSource`,
//! `SimpleMediaStream`) and Simon Mourier's VCamSample (`MediaSource`,
//! `MediaStream`).
//!
//! # The DLL
//!
//! The app's DLL is a crate of its own, `crate-type = ["cdylib"]`, that
//! depends on this one and the app's [`win_vcam::Identity`], and exports
//! its [`App`]:
//!
//! ```ignore
//! static APP: win_vcam_source::App = win_vcam_source::App::new(my_app::IDENTITY, "my-app-vcam");
//! win_vcam_source::export!(APP);
//! ```
//!
//! The camera service loads only what Windows has (Microsoft's
//! VirtualCamera sample, "Updates" and FAQ 1: a missing dependency fails the
//! camera with `MOD_NOT_FOUND`), and Windows doesn't have Visual C++'s
//! runtime (`vcruntime140.dll`), which Rust's MSVC targets link. So the
//! DLL's crate links it in, with the Universal CRT (which Windows has) from
//! Windows, in a build script of its own (Cargo passes link arguments only
//! to the package whose build script gives them):
//!
//! ```ignore
//! fn main() {
//!     if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") {
//!         return;
//!     }
//!     for arg in [
//!         "/NODEFAULTLIB:msvcrt.lib",
//!         "/NODEFAULTLIB:vcruntime.lib",
//!         // libcmt's own default: the Universal CRT linked in.
//!         "/NODEFAULTLIB:libucrt.lib",
//!         "libcmt.lib",
//!         "libvcruntime.lib",
//!         "ucrt.lib",
//!         // That `DllGetClassObject` and the rest should be `PRIVATE`
//!         // (left out of the import library): nothing links against it.
//!         "/IGNORE:4104",
//!     ] {
//!         println!("cargo:rustc-cdylib-link-arg={arg}");
//!     }
//! }
//! ```
//!
//! `crt-static` would link both runtimes in, for every crate of the
//! workspace; this changes the DLL's alone.

mod activate;
mod attributes;
mod factory;
mod source;
mod stream;
#[cfg(test)]
mod tests;

use std::ffi::c_void;
use std::fmt::Display;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

pub use win_vcam;
use win_vcam::{Identity, THREADING_MODEL};
use windows::Win32::Foundation::{CLASS_E_CLASSNOTAVAILABLE, E_POINTER, E_UNEXPECTED, HMODULE, S_FALSE, S_OK};
use windows::Win32::Media::MediaFoundation::IMFAttributes;
use windows::Win32::System::Com::IClassFactory;
use windows::Win32::System::Diagnostics::Debug::OutputDebugStringW;
use windows::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_PIN, GetModuleFileNameW, GetModuleHandleExW,
};
use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, REG_SZ, RegDeleteTreeW, RegSetKeyValueW};
use windows::Win32::System::SystemServices::DLL_PROCESS_ATTACH;
use windows::core::{HSTRING, Interface, PCWSTR};

/// The app whose DLL this is: its source's identity, its log's name, and
/// what it's told.
pub struct App {
    pub identity: Identity,
    /// The log's name: its lines' prefix for a debugger, and `<log>.log` in
    /// the process's temporary directory (the camera service's,
    /// LocalService's, is
    /// `C:\Windows\ServiceProfiles\LocalService\AppData\Local\Temp`).
    pub log: &'static str,
    /// Called as a source is made for one of the app's cameras, with the
    /// camera's attributes, those the app gave it among them
    /// (`win_vcam::VirtualCamera::start`): to start the app's diagnostics,
    /// for one.
    pub activated: fn(&IMFAttributes),
    /// Called with each error that fails a camera or blacks it out: what
    /// failed, and why. The why may name the camera's shared memory, and so
    /// its user's SID.
    pub error: fn(&str, &dyn Display),
}

impl App {
    /// An app told nothing: [`Self::activated`] and [`Self::error`] do
    /// nothing.
    pub const fn new(identity: Identity, log: &'static str) -> Self {
        Self { identity, log, activated: ignore_camera, error: ignore_error }
    }
}

fn ignore_camera(_: &IMFAttributes) {}

fn ignore_error(_: &str, _: &dyn Display) {}

/// The DLL's app, which its exports set first.
static APP: OnceLock<&'static App> = OnceLock::new();
/// This DLL, as Windows loaded it.
static MODULE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
/// Objects of this DLL alive: it can be unloaded at none.
static OBJECTS: AtomicUsize = AtomicUsize::new(0);

/// The DLL's app. Every way into the DLL sets it first, from the app's own
/// [`export!`].
fn app() -> &'static App {
    APP.get().expect("the DLL's exports set its app first")
}

/// Counts its owner among [`OBJECTS`].
pub(crate) struct Counted;

impl Counted {
    pub(crate) fn new() -> Self {
        OBJECTS.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        OBJECTS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A line for a debugger (the camera service has no console: DebugView, or
/// Microsoft's `Debug-FrameServer` scripts), and for the app's log, in the
/// process's temporary directory ([`App::log`]). The file is kept under
/// 1 MB, its predecessor beside it as `<log>.log.old`. It holds what the
/// source did, not what it was given: no names, pictures or SIDs.
pub fn log(message: &str) {
    let name = APP.get().map_or("win-vcam", |app| app.log);
    let line = HSTRING::from(format!("{name}: {message}\n"));
    unsafe { OutputDebugStringW(PCWSTR(line.as_ptr())) };
    let time = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    let path = std::env::temp_dir().join(format!("{name}.log"));
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 1 << 20) {
        let _ = std::fs::rename(&path, path.with_extension("log.old"));
    }
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        use std::io::Write;
        let _ = writeln!(
            file,
            "{:02}:{:02}:{:02}.{:03} [{}] {message}",
            time.wHour,
            time.wMinute,
            time.wSecond,
            time.wMilliseconds,
            std::process::id()
        );
    }
}

/// Tells the app of an error that fails a camera or blacks it out
/// ([`App::error`]), which the caller has logged.
pub(crate) fn report(what: &str, why: &dyn Display) {
    (app().error)(what, why);
}

/// Keeps this DLL loaded until the process ends, whatever
/// `DllCanUnloadNow` answers: for threads of the app's that run its code
/// past its objects' lives, such as a diagnostics SDK's.
pub fn pin() {
    let mut module = HMODULE::default();
    // Any address inside this DLL names it: this function's.
    let inside = PCWSTR(pin as *const () as *const u16);
    let flags = GET_MODULE_HANDLE_EX_FLAG_PIN | GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS;
    if let Err(e) = unsafe { GetModuleHandleExW(flags, inside, &mut module) } {
        log(&format!("pinning this DLL: {e}"));
    }
}

/// Exports the DLL's COM functions for `$app`, a `static` [`App`]:
/// `DllMain`, `DllGetClassObject`, `DllCanUnloadNow`, `DllRegisterServer`
/// and `DllUnregisterServer`. Once, in the app's DLL's crate.
#[macro_export]
macro_rules! export {
    ($app:path) => {
        #[unsafe(no_mangle)]
        pub extern "system" fn DllMain(
            module: *mut ::core::ffi::c_void,
            reason: u32,
            _reserved: *mut ::core::ffi::c_void,
        ) -> i32 {
            $crate::__export::dll_main(&$app, module, reason)
        }

        /// # Safety
        /// COM's contract: valid pointers from the caller.
        #[unsafe(no_mangle)]
        pub unsafe extern "system" fn DllGetClassObject(
            clsid: *const $crate::__export::GUID,
            iid: *const $crate::__export::GUID,
            out: *mut *mut ::core::ffi::c_void,
        ) -> $crate::__export::HRESULT {
            unsafe { $crate::__export::dll_get_class_object(&$app, clsid, iid, out) }
        }

        #[unsafe(no_mangle)]
        pub extern "system" fn DllCanUnloadNow() -> $crate::__export::HRESULT {
            $crate::__export::dll_can_unload_now()
        }

        #[unsafe(no_mangle)]
        pub extern "system" fn DllRegisterServer() -> $crate::__export::HRESULT {
            $crate::__export::dll_register_server(&$app)
        }

        #[unsafe(no_mangle)]
        pub extern "system" fn DllUnregisterServer() -> $crate::__export::HRESULT {
            $crate::__export::dll_unregister_server(&$app)
        }
    };
}

/// What [`export!`]'s functions call: not an API of its own.
#[doc(hidden)]
pub mod __export {
    pub use windows::core::{GUID, HRESULT};

    use super::*;

    /// What `DllRegisterServer` answers when it can't (olectl.h).
    const SELFREG_E_CLASS: HRESULT = HRESULT(0x8004_0201_u32 as i32);

    pub fn dll_main(app: &'static App, module: *mut c_void, reason: u32) -> i32 {
        if reason == DLL_PROCESS_ATTACH {
            let _ = APP.set(app);
            MODULE.store(module, Ordering::SeqCst);
        }
        1
    }

    /// The class factory for the app's class, the only class here.
    ///
    /// # Safety
    /// COM's contract: valid pointers from the caller.
    pub unsafe fn dll_get_class_object(
        app: &'static App,
        clsid: *const GUID,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> HRESULT {
        let _ = APP.set(app);
        if out.is_null() || clsid.is_null() || iid.is_null() {
            return E_POINTER;
        }
        unsafe { *out = std::ptr::null_mut() };
        if unsafe { *clsid } != app.identity.clsid {
            return CLASS_E_CLASSNOTAVAILABLE;
        }
        let factory: IClassFactory = factory::Factory::new().into();
        unsafe { factory.query(iid, out) }
    }

    pub fn dll_can_unload_now() -> HRESULT {
        if OBJECTS.load(Ordering::SeqCst) == 0 { S_OK } else { S_FALSE }
    }

    /// Registers the class (`regsvr32`): [`Identity::class_key`] under
    /// `HKEY_LOCAL_MACHINE`, its server this DLL ([`Identity::server_key`]).
    /// An installer writes the same keys, from the same functions.
    pub fn dll_register_server(app: &'static App) -> HRESULT {
        let _ = APP.set(app);
        match register(&app.identity) {
            Ok(()) => S_OK,
            Err(e) => {
                log(&format!("registering: {e}"));
                SELFREG_E_CLASS
            }
        }
    }

    /// Removes the class (`regsvr32 /u`).
    pub fn dll_unregister_server(app: &'static App) -> HRESULT {
        let _ = APP.set(app);
        let key = HSTRING::from(app.identity.class_key());
        match unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, &key) }.ok() {
            Ok(()) => S_OK,
            Err(e) if e.code() == windows::Win32::Foundation::ERROR_FILE_NOT_FOUND.to_hresult() => S_OK,
            Err(e) => {
                log(&format!("unregistering: {e}"));
                SELFREG_E_CLASS
            }
        }
    }
}

fn register(identity: &Identity) -> Result<(), String> {
    let module = MODULE.load(Ordering::SeqCst);
    if module.is_null() {
        return Err(E_UNEXPECTED.to_string());
    }
    let mut path = vec![0u16; 32_768];
    let length = unsafe { GetModuleFileNameW(Some(HMODULE(module)), &mut path) } as usize;
    if length == 0 || length >= path.len() {
        return Err("this DLL's path".into());
    }
    let path = String::from_utf16_lossy(&path[..length]);
    set(&identity.class_key(), None, identity.name)?;
    let server = identity.server_key();
    set(&server, None, &path)?;
    set(&server, Some("ThreadingModel"), THREADING_MODEL)
}

/// A string value under `HKEY_LOCAL_MACHINE`, its key made if need be.
fn set(key: &str, name: Option<&str>, value: &str) -> Result<(), String> {
    let data: Vec<u16> = value.encode_utf16().chain(Some(0)).collect();
    let (key_name, value_name) = (HSTRING::from(key), name.map(HSTRING::from));
    let status = unsafe {
        RegSetKeyValueW(
            HKEY_LOCAL_MACHINE,
            &key_name,
            value_name.as_ref().map_or(PCWSTR::null(), |n| PCWSTR(n.as_ptr())),
            REG_SZ.0,
            Some(data.as_ptr().cast()),
            (data.len() * 2) as u32,
        )
    };
    status.ok().map_err(|e| format!(r"HKLM\{key}: {e}"))
}
