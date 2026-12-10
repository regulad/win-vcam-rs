# Agent notes for win-vcam-rs

win-vcam-rs makes Windows 11 virtual cameras from Rust: a Media Foundation
media source that an app's own DLL exports, and the app's side, which makes
the cameras and hands them their pictures. Parker named it (2026-12-10),
after a search found no Rust crate that would do:

- `virtualcam` 1.0.0 (AGPL-3.0) is a C++ media source with one camera for
  the whole machine, of one fixed format;
- `virtual-camera-sdk` wraps a driver in C++, with a paid full version;
- `virtualcam-rs` 0.1.0 (2023) names no repository.

## Why

Koala (`regulad/Koala`) made the camera first (2026-11-21), to show an
iPhone's camera to Windows apps. Parker's interposer, which measures how vMix
keeps several inputs together, needed several cameras at once, at vMix's
59.94. Parker had decided (2026-12-09) that if the interposer used a virtual
camera, Koala's would move to a repository both use, rather than be copied.
So its crates came here with their history (`git filter-repo`), and were
made any app's.

## Scope

- **Windows 11's own virtual cameras** (`MFCreateVirtualCamera`): a
  software camera source, made for the current user, for the app's session.
  No driver.
- **NV12, in BT.709's colors and limited range,** of any size and rate a
  camera's `Format` allows.
- **Each app its own media source:** its own DLL, COM class and
  shared-memory namespace (`win_vcam::Identity`), so that two apps never
  share one, or uninstall each other's.
- **Platform:** Windows 11, on x64 at the x86-64-v3 level
  (`.cargo/config.toml`) and on ARM64.
- **Published** (Parker, 2026-12-10): public on GitHub from the start, as
  beamdump is, and not on crates.io until it settles. Its apps depend on a
  commit of it, Koala and the interposer among them.
- **The crates** (Parker, 2026-12-10): `win-vcam`, the app's side, and
  `win-vcam-source`, the media source.

## How it works

```text
the app (win-vcam: VirtualCamera)       makes the camera, as the app's class
   | writes each picture
   v
shared memory, Global\<namespace>.2.<SID>.<ID>         (win-vcam: frames)
   | reads the latest
   v
Windows' camera service (Frame Server, LocalService, session 0)
   +- the app's DLL, exporting win-vcam-source           (export!)
   |
   v
apps: Camera, browsers, OBS, vMix, ...
```

- **The camera** (`win_vcam::VirtualCamera`): made with
  `MFCreateVirtualCamera` for the current user, for as long as it lives (a
  session camera), named as apps list it. Its attributes
  (`win_vcam::CameraAttributes`) tell the source the user's SID, the
  camera's ID among the app's cameras, and its format; the app may add its
  own, which its DLL's hooks read (`win_vcam_source::App`), as Koala tells
  its source whether its user allows diagnostics.
- **The shared memory** (`win_vcam::frames`): one section and event a
  camera, made by the source, since only a process in session 0 can make an
  object in the global namespace, and allowed to the system, LocalService
  and that SID. The source checks that the SID is one as Windows writes
  it before it puts it in the section's security descriptor, and takes
  sizes from the camera's attributes, never from the section, which the
  user can write.
- **The media source** (`win-vcam-source`): a COM class the camera service
  loads from the app's DLL, which exports it with `win_vcam_source::export!`.
  One stream, of the camera's format. It answers the service's requests with
  the latest picture, and with black once the app has gone quiet for 2 s, in
  samples of its own in memory: it touches no GPU (`stream.rs` says why).
  It logs what it does to the app's log in the service's temporary
  directory (`C:\Windows\ServiceProfiles\LocalService\AppData\Local\Temp`,
  which takes Administrator rights to read).
- **The DLL's link:** the camera service loads only what Windows has, so the
  DLL links Visual C++'s runtime in. Cargo takes link arguments only from
  the DLL's own package, so its build script gives them
  (`win-vcam-source`'s crate documentation has it).

## Installing an app's source

The source is a COM class under `HKEY_LOCAL_MACHINE`, since the service reads
no user's classes, and its DLL must be where LocalService can read it, not in
a user's profile. So it takes Administrator rights, once: copy the DLL to
such a folder (Koala's goes to `%ProgramData%\Koala` for trials, and to
`C:\Program Files\Koala` from its installer), grant LocalService (`S-1-5-19`)
read and execute on it, and register it with `regsvr32`, whose
`DllRegisterServer` writes `Identity::class_key` and `Identity::server_key`.
An installer writes the same keys from the same functions. Stop the camera
services (`FrameServer` and `FrameServerMonitor`) first, so that a copy they
hold is let go; Windows starts them again when an app next wants a camera.

## What was tried

In Koala, on 2026-11-21, with one camera of 1920x1080 at 30:

- **The source in-process** (its test, `tests.rs`): activated with the
  camera's attributes, it starts, sends black, then the app's picture byte
  for byte. The presentation descriptor's stream has to be selected when
  it's made: `MFCreatePresentationDescriptor` leaves it off, and the service
  starts nothing.
- **FFmpeg's DirectShow input** took 149 pictures in 5 s, 1920x1080, of
  what Koala replayed into the camera. Windows offered it to DirectShow as
  YUY2, converting, and DirectShow apps list it by its name followed by
  ` (Windows Virtual Camera)`.
- **The app killed:** the camera went with it.
- **The Camera app** opens it, given a GPU device, which the source declines
  (`stream.rs` says why). It can't while another app controls the camera
  (here, FFmpeg's DirectShow input, which the camera service makes its
  `MASTER`): it asks a few times in a second, then moves to another camera.
  Any camera does that; a USB webcam did, held by FFmpeg the same way.
- **Koala's trial 30 crashed Windows** (bugcheck 0x133,
  `DPC_WATCHDOG_VIOLATION`). Not the source's, from its dump and the camera
  service's events:
  1. FFmpeg held this camera, and opening the Camera app, which couldn't
     have it, cycled through the others;
  2. the built-in camera's stream (`DISPLAY\AMDISP_01`, on the AMD GPU's
     image processor) hung in Stop on a locked device
     (`MF_E_DXGI_VIDEO_DEVICE_LOCKED`), until the camera service's watchdog
     asked for a live kernel dump, 20 s later;
  3. the dump's gathering of the processors (`nt!IopLiveDumpCorralDpc`)
     waited 20 s on one running WSL's virtual machine
     (`winhvr!WinHvpVpDispatchLoop` in `vmmemWSL`), and the DPC watchdog
     stopped Windows. The same stack, with WSL: `microsoft/WSL#10843`.

  Koala's trials after it ran with WSL off: a live dump then completes, and
  is kept in `C:\Windows\LiveKernelReports`, naming what asked for it. Parker
  chose (2026-12-10) not to stop WSL for trials here: if the crash comes
  again, it's noted.

## Prior art

Followed, both MIT: Microsoft's Windows-Camera `Samples/VirtualCamera`
(`SimpleMediaSource`, `SimpleMediaStream`: events, attributes, the sensor
profile, the allocator) and Simon Mourier's VCamSample (registration, the
activator, where the DLL can live). The contract is Microsoft's "Frame Server
Custom Media Source." For the shared memory: DeskCam
(`sinnafuls/rust-virtual-cam`, Rust, windows-rs 0.62; read, not copied: it
has no license file) and `bj-rn/VL.Video.VirtualCamera` (MIT), whose sources
make a `Global\` section that the app opens.

## Open

- **Formats:** NV12 alone. Apps that want others (YUY2, RGB32 for some
  DirectShow ones) are untried; Windows converted to YUY2 for FFmpeg.
- **Apps:** Windows' Camera works, and FFmpeg's DirectShow input; browsers,
  Teams, and the like are untried. Teams showed another virtual camera's
  preview but sent nothing (VCamSample's notes).

## Layout

The root holds what its tools read from there: `Cargo.toml` and
`Cargo.lock` (Cargo), `rustfmt.toml` (rustfmt, 120 columns, as Koala's),
`.pre-commit-config.yaml` and `git-conventional-commits.yaml` (pre-commit and
its commit-message hook), `.gitattributes` and `.gitignore` (Git), and
`LICENSE.md`, the AGPL as gnu.org publishes it, byte for byte. `.cargo/`
holds Cargo's settings, `.github/settings.yml` the repository's settings for
the Settings app, and `.vscode/ltex.dictionary.en-US.txt` the words LTeX+
and Codebook read. The crates are in `crates/`.

## License

AGPL-3.0-or-later.
