//! The source in this process, driven as the camera service drives it:
//! activated with the camera's attributes, started, given the app's
//! picture through the shared memory, asked for a sample.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use win_vcam::frames::{self, Writer};
use win_vcam::{CameraAttributes, Format, Identity};
use windows::Win32::Media::KernelStreaming::PINNAME_VIDEO_CAPTURE;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::core::{GUID, IUnknown, Interface};

/// How many sources the app was shown a camera for.
static ACTIVATED: AtomicUsize = AtomicUsize::new(0);

static APP: crate::App = crate::App {
    activated: |_| {
        ACTIVATED.fetch_add(1, Ordering::SeqCst);
    },
    ..crate::App::new(
        Identity { clsid: GUID::from_u128(0x1), name: "win-vcam-source's tests", namespace: "WinVcam.SourceTests" },
        "win-vcam-source-tests",
    )
};

/// Small, so that a debug build copies it quickly, at vMix's rate.
const FORMAT: Format = Format { width: 320, height: 180, rate: (60000, 1001) };

/// The next event of `kind` from a generator, within a second.
fn event(generator: &IMFMediaEventGenerator, kind: i32) -> IMFMediaEvent {
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match unsafe { generator.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
            Ok(e) if unsafe { e.GetType() }.unwrap() == kind as u32 => return e,
            Ok(e) => println!("event {} while waiting for {kind}", unsafe { e.GetType() }.unwrap()),
            Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => std::thread::sleep(Duration::from_millis(5)),
            Err(e) => panic!("GetEvent: {e}"),
        }
        assert!(Instant::now() < deadline, "no event {kind} within a second");
    }
}

/// An event's object.
fn object<T: Interface>(event: &IMFMediaEvent) -> T {
    let value = unsafe { event.GetValue() }.unwrap();
    IUnknown::try_from(&value).unwrap().cast().unwrap()
}

/// The NV12 picture in a sample, rows unpadded.
fn picture(sample: &IMFSample) -> Vec<u8> {
    let buffer = unsafe { sample.ConvertToContiguousBuffer() }.unwrap();
    let (mut data, mut length) = (std::ptr::null_mut(), 0u32);
    unsafe { buffer.Lock(&mut data, None, Some(&mut length)) }.unwrap();
    let out = unsafe { std::slice::from_raw_parts(data, length as usize) }.to_vec();
    unsafe { buffer.Unlock() }.unwrap();
    out
}

#[test]
fn a_started_source_answers_a_request_with_the_apps_picture() {
    let _ = crate::APP.set(&APP);
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }.unwrap();
    let user = frames::current_user_sid().unwrap();
    let activate = crate::activate::create().unwrap();
    assert!(
        unsafe { activate.ActivateObject::<IMFMediaSourceEx>() }.is_err(),
        "a camera that says nothing has no source"
    );
    // As VirtualCamera sets them on the camera, and the camera service
    // passes them on.
    let told = CameraAttributes { user: user.clone(), id: "test".into(), format: FORMAT };
    told.set(&activate.cast().unwrap()).unwrap();
    let source: IMFMediaSourceEx = unsafe { activate.ActivateObject() }.unwrap();
    assert_eq!(ACTIVATED.load(Ordering::SeqCst), 2, "the app was shown both cameras");
    // What the camera service reads before starting it.
    let attributes = unsafe { source.GetSourceAttributes() }.unwrap();
    assert!(unsafe { attributes.GetUnknown::<IUnknown>(&MF_DEVICEMFT_SENSORPROFILE_COLLECTION) }.is_ok());
    let stream_attributes = unsafe { source.GetStreamAttributes(0) }.unwrap();
    assert_eq!(unsafe { stream_attributes.GetGUID(&MF_DEVICESTREAM_STREAM_CATEGORY) }.unwrap(), PINNAME_VIDEO_CAPTURE);
    let descriptor = unsafe { source.CreatePresentationDescriptor() }.unwrap();
    let (mut selected, mut stream_descriptor) = (Default::default(), None);
    unsafe { descriptor.GetStreamDescriptorByIndex(0, &mut selected, &mut stream_descriptor) }.unwrap();
    let media_type =
        unsafe { stream_descriptor.unwrap().GetMediaTypeHandler().unwrap().GetCurrentMediaType() }.unwrap();
    assert_eq!(unsafe { media_type.GetGUID(&MF_MT_SUBTYPE) }.unwrap(), MFVideoFormat_NV12);
    assert_eq!(
        unsafe { media_type.GetUINT64(&MF_MT_FRAME_SIZE) }.unwrap(),
        (u64::from(FORMAT.width) << 32) | u64::from(FORMAT.height)
    );
    assert_eq!(unsafe { media_type.GetUINT64(&MF_MT_FRAME_RATE) }.unwrap(), (60000 << 32) | 1001);

    unsafe { source.Start(&descriptor, std::ptr::null(), &PROPVARIANT::default()) }.unwrap();
    let generator: IMFMediaEventGenerator = source.cast().unwrap();
    let stream: IMFMediaStream = object(&event(&generator, MENewStream.0));
    event(&generator, MESourceStarted.0);
    let stream_events: IMFMediaEventGenerator = stream.cast().unwrap();
    event(&stream_events, MEStreamStarted.0);

    // Black, before the app has written.
    unsafe { stream.RequestSample(None) }.unwrap();
    let sample: IMFSample = object(&event(&stream_events, MEMediaSample.0));
    let got = picture(&sample);
    assert_eq!(got.len(), FORMAT.frame_size());
    assert!(got[..(FORMAT.width * FORMAT.height) as usize].iter().all(|&y| y == 16), "black luma");
    assert!(unsafe { sample.GetSampleTime() }.unwrap() > 0);
    assert_eq!(unsafe { sample.GetSampleDuration() }.unwrap(), 166_833);

    // The app's picture, once the stream has made its shared memory.
    let names = crate::stream::names(&told).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut writer = loop {
        if let Some(writer) = Writer::open(&names).unwrap() {
            break writer;
        }
        assert!(Instant::now() < deadline, "the stream made no shared memory");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(writer.format(), FORMAT);
    let app: Vec<u8> = (0..FORMAT.frame_size()).map(|i| (i % 253) as u8).collect();
    writer.write(FORMAT.width, FORMAT.height, &app);
    std::thread::sleep(Duration::from_millis(50));
    unsafe { stream.RequestSample(None) }.unwrap();
    let sample: IMFSample = object(&event(&stream_events, MEMediaSample.0));
    assert!(picture(&sample) == app, "the app's picture, as written");

    unsafe { source.Stop() }.unwrap();
    event(&stream_events, MEStreamStopped.0);
    event(&generator, MESourceStopped.0);
    unsafe { source.Shutdown() }.unwrap();
}
