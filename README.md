# win-vcam-rs

Windows 11 virtual cameras from Rust. An app makes cameras that every other
app lists as cameras of their own, and writes their pictures, NV12 of a size
and rate each camera has, into memory that the camera reads. Windows' own
virtual cameras (`MFCreateVirtualCamera`) do the rest: no driver is
installed.

- **`win-vcam`**, the app's side: makes a camera (`VirtualCamera`) and
  writes its pictures (`frames::Writer`).
- **`win-vcam-source`**, the camera's media source: the COM class Windows'
  camera service loads, which the app's own DLL exports.

Each app has a media source of its own, with its own COM class
(`win_vcam::Identity`), so that two apps' cameras never mix.

## Requirements

- Windows 11, on x64 or ARM64.
- Administrator rights once, to register the app's DLL.

## Use

Not on crates.io yet: depend on a commit of this repository.

```toml
[dependencies]
win-vcam = { git = "https://github.com/regulad/win-vcam-rs", rev = "<commit>" }
```

The app and its DLL share one identity:

```rust
pub const IDENTITY: win_vcam::Identity = win_vcam::Identity {
    clsid: windows::core::GUID::from_u128(0x00000000_0000_0000_0000_000000000000), // a GUID of your own
    name: "My app's virtual camera",
    namespace: "MyApp.Camera",
};
```

The DLL is a crate of its own (`crate-type = ["cdylib"]`) that depends on
`win-vcam-source` and exports it; its build script links Visual C++'s runtime
in, as `win-vcam-source`'s documentation shows:

```rust
static APP: win_vcam_source::App = win_vcam_source::App::new(my_app::IDENTITY, "my-app-vcam");
win_vcam_source::export!(APP);
```

Register the DLL from a folder that Windows' camera service can read, as
`AGENTS.md` describes. Then the app makes a camera and feeds it:

```rust
use win_vcam::{Camera, Format, VirtualCamera, frames::Writer};

let format = Format { width: 1920, height: 1080, rate: (60000, 1001) };
let camera = VirtualCamera::start(&IDENTITY, &Camera { name: "My camera", id: "1", format }, |_| Ok(()))?;
// Once an app has opened the camera:
if let Some(mut writer) = Writer::open(camera.names())? {
    writer.write(format.width, format.height, &nv12);
}
```

## LLM usage

<!--AI_USAGE_DISCLOSED-->
Anthropic's Claude Code using the model Claude Opus 5.5 was used to accelerate
the iteration of this project.

## License

win-vcam-rs is free software: you can redistribute it and/or modify it under
the terms of the GNU Affero General Public License as published by the Free
Software Foundation, either version 3 or (at your option) any later version.
See [LICENSE.md](LICENSE.md).
