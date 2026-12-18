//! Tunnel owns the sockets, discovery, PTP and routing. Only the manager
//! thread accesses the HAL pipes. The network thread moves whole PCM frames.
use std::ffi::{c_char, CStr};
use std::fs::{self, File};
use std::io::{self, Write};
use std::net::Ipv4Addr;
use std::path::Path;
use std::time::{Duration, Instant};
use std::{ptr, slice, thread};

use rtrb::{Consumer, Producer, RingBuffer};
use tunnel_device::{Adoption, Device, DeviceConfig, DeviceError};
use tunnel_host::audio::{from_f32, to_f32, AudioApp, Block, MAX_FRAMES};
use tunnel_host::net::{Interfaces, NetError};
use tunnel_types::{EndpointDecl, EndpointId, EndpointKind, Interface, SampleRate};
use uuid::Uuid;

struct NetworkAudio {
    channels: usize,
    scratch: Box<[f32]>,
    capture: Producer<f32>,
    playback: Consumer<f32>,
}

struct ManagerAudio {
    capture: Consumer<f32>,
    playback: Producer<f32>,
}

fn audio_pair(channels: usize) -> (NetworkAudio, ManagerAudio) {
    let (capture_tx, capture_rx) = RingBuffer::new(1024 * channels);
    let (playback_tx, playback_rx) = RingBuffer::new(1024 * channels);
    (
        NetworkAudio {
            channels,
            scratch: vec![0.0; MAX_FRAMES * channels].into_boxed_slice(),
            capture: capture_tx,
            playback: playback_rx,
        },
        ManagerAudio {
            capture: capture_rx,
            playback: playback_tx,
        },
    )
}

impl AudioApp for NetworkAudio {
    fn process(&mut self, block: &mut Block<'_>) {
        let pcm = &mut self.scratch[..block.frames() * self.channels];
        let mut planar = [0.0; MAX_FRAMES];
        for channel in 0..self.channels {
            if let Some(sink) = block.sink(1, channel as u16) {
                to_f32(sink, &mut planar);
            } else {
                planar.fill(0.0);
            }
            for (frame, sample) in pcm.chunks_exact_mut(self.channels).zip(planar) {
                frame[channel] = sample;
            }
        }
        // Never wait for a slow or absent HAL client. A full queue drops
        // the new block and an empty playback queue leaves silent sources.
        let _ = self.capture.push_entire_slice(pcm);
        if self.playback.pop_entire_slice(pcm).is_ok() {
            for channel in 0..self.channels {
                if let Some(source) = block.source(0, channel as u16) {
                    for (sample, frame) in planar.iter_mut().zip(pcm.chunks_exact(self.channels)) {
                        *sample = frame[channel];
                    }
                    from_f32(&planar, source);
                }
            }
        }
    }
}

fn endpoint(
    dir: &Path,
    kind: EndpointKind,
    label: &str,
    channels: u16,
) -> io::Result<EndpointDecl> {
    // Stable endpoint IDs let the master restore existing routes on restart.
    let path = dir.join(format!("{label}.uuid"));
    let id = match fs::read(&path) {
        Ok(bytes) => bytes.try_into().map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "Invalid Tunnel endpoint ID")
        })?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // Publish only a complete ID. A short file would block every start.
            let bytes = Uuid::now_v7().into_bytes();
            let partial = dir.join(format!("{label}.uuid.partial"));
            let mut file = File::create(&partial)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            fs::rename(partial, path)?;
            bytes
        }
        Err(error) => return Err(error),
    };
    Ok(EndpointDecl {
        id: EndpointId(id),
        kind,
        channel_count: channels,
        label: format!("OpenSoundcard {label}"),
        channel_labels: None,
    })
}

pub struct OscTunnel {
    device: Device,
    audio: ManagerAudio,
    channels: usize,
}

fn start(
    address: Ipv4Addr,
    prefix: u8,
    channels: u16,
    dir: &Path,
) -> Result<OscTunnel, Box<dyn std::error::Error>> {
    if !matches!(channels, 2 | 8 | 16 | 32 | 64 | 128)
        || prefix > 32
        || address.is_unspecified()
        || address.is_multicast()
    {
        return Err("Invalid Tunnel interface or channel count".into());
    }
    let mut config = DeviceConfig::host(
        "OpenSoundcard",
        Interfaces {
            a: Interface { address, prefix },
            b: None,
        },
    );
    // macOS denies an unprivileged app binding a specific interface on
    // 319/320. Use the same high PTP ports as Tunnel's sound-card tests.
    config.ports.ptp_event = 15319;
    config.ports.ptp_general = 15320;
    fs::create_dir_all(dir)?;
    config.capabilities.sample_rates = vec![SampleRate::Hz96000];
    config.endpoints = vec![
        endpoint(dir, EndpointKind::Source, "Playback", channels)?,
        endpoint(dir, EndpointKind::Sink, "Capture", channels)?,
    ];
    // A stopped device's socket readers close up to 200 ms after shutdown.
    let deadline = Instant::now() + Duration::from_secs(1);
    let (device, audio) = loop {
        let (network, audio) = audio_pair(usize::from(channels));
        match Device::start(config.clone(), dir, Box::new(network)) {
            Ok(device) => break (device, audio),
            Err(DeviceError::Net(NetError::Bind { source, .. }))
                if source.kind() == io::ErrorKind::AddrInUse && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(50));
            }
            Err(error) => return Err(error.into()),
        }
    };
    Ok(OscTunnel {
        device,
        audio,
        channels: usize::from(channels),
    })
}

unsafe fn message(out: *mut c_char, capacity: usize, text: &str) {
    if out.is_null() || capacity == 0 {
        return;
    }
    let length = text.len().min(capacity - 1);
    unsafe {
        std::ptr::copy_nonoverlapping(text.as_ptr(), out.cast(), length);
        *out.add(length) = 0;
    }
}

/// Start a Tunnel host. IPv4 is a host-order integer (127.0.0.1 = 0x7f000001).
/// # Safety
/// dir is a terminated UTF-8 string, error is writable for capacity bytes.
/// Use the returned handle on one thread and stop it once.
#[no_mangle]
pub unsafe extern "C" fn osc_tunnel_start(
    ip: u32,
    prefix: u8,
    channels: u16,
    dir: *const c_char,
    error: *mut c_char,
    capacity: usize,
) -> *mut OscTunnel {
    if dir.is_null() {
        return std::ptr::null_mut();
    }
    let Ok(path) = unsafe { CStr::from_ptr(dir) }.to_str() else {
        return std::ptr::null_mut();
    };
    match start(ip.into(), prefix, channels, Path::new(path)) {
        Ok(session) => Box::into_raw(Box::new(session)),
        Err(e) => {
            unsafe { message(error, capacity, &e.to_string()) };
            std::ptr::null_mut()
        }
    }
}

/// Move a complete interleaved buffer in either direction. False means full or empty.
/// # Safety
/// session must be live and exclusive. pcm is writable for samples floats, or
/// readable for samples floats when playback is true.
#[no_mangle]
pub unsafe extern "C" fn osc_tunnel_transfer(
    session: *mut OscTunnel,
    pcm: *mut f32,
    samples: usize,
    playback: bool,
) -> bool {
    let Some(session) = (unsafe { session.as_mut() }) else {
        return false;
    };
    if pcm.is_null()
        || samples == 0
        || samples > 1024 * session.channels
        || !samples.is_multiple_of(session.channels)
    {
        return false;
    }
    if playback {
        session
            .audio
            .playback
            .push_entire_slice(unsafe { slice::from_raw_parts(pcm, samples) })
            .is_ok()
    } else {
        // Copy through the raw pointer. C may pass uninitialized storage.
        let Ok(chunk) = session.audio.capture.read_chunk(samples) else {
            return false;
        };
        let (first, second) = chunk.as_slices();
        unsafe {
            ptr::copy_nonoverlapping(first.as_ptr(), pcm, first.len());
            ptr::copy_nonoverlapping(second.as_ptr(), pcm.add(first.len()), second.len());
        }
        chunk.commit_all();
        true
    }
}

/// Return received media packets and describe adoption and PTP state.
/// # Safety
/// session must be live and exclusive. out is writable for capacity bytes.
#[no_mangle]
pub unsafe extern "C" fn osc_tunnel_status(
    session: *const OscTunnel,
    out: *mut c_char,
    capacity: usize,
) -> u64 {
    let Some(session) = (unsafe { session.as_ref() }) else {
        return 0;
    };
    let status = session.device.status();
    let state = match status.adoption {
        Adoption::Unadopted => "Waiting for adoption".to_string(),
        Adoption::Adopted {
            sample_rate: SampleRate::Hz96000,
            ..
        } => {
            let clock = status
                .clock
                .map_or_else(|| "Starting".into(), |clock| format!("{clock:?}"));
            format!(
                "PTP {clock} · {} RX flows",
                status.media.as_ref().map_or(0, |m| m.rx.len())
            )
        }
        _ => "Requires a 96 kHz system".to_string(),
    };
    unsafe { message(out, capacity, &format!("{} · {state}", status.device)) };
    status
        .media
        .map_or(0, |media| media.rx.iter().map(|flow| flow.received).sum())
}

/// # Safety
/// Stop a live handle exactly once after the last transfer.
#[no_mangle]
pub unsafe extern "C" fn osc_tunnel_stop(session: *mut OscTunnel) {
    if !session.is_null() {
        let session = unsafe { Box::from_raw(session) };
        session.device.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU16;
    use std::time::Duration;
    use tunnel_device::{SimDeviceSpec, SimSystem};
    use tunnel_types::{ClockState, RouteOp, RouteOpKind, RouteRange};

    #[test]
    fn stereo_and_128_channel_cards_exchange_every_channel() {
        for channels in [2, 128] {
            exchange_audio(channels);
        }
    }

    fn exchange_audio(channels: u16) {
        let mut sim = SimSystem::new(4);
        let mut card = |n: u8| {
            let (network, manager) = audio_pair(usize::from(channels));
            let mut spec = SimDeviceSpec::host(&format!("card-{n}"), [10, 0, 0, n]);
            spec.config.capabilities.sample_rates = vec![SampleRate::Hz96000];
            spec.config.endpoints = [EndpointKind::Source, EndpointKind::Sink]
                .into_iter()
                .enumerate()
                .map(|(index, kind)| EndpointDecl {
                    id: EndpointId([n * 2 + index as u8; 16]),
                    kind,
                    channel_count: channels,
                    label: format!("port-{index}"),
                    channel_labels: None,
                })
                .collect();
            spec.app = Box::new(network);
            (sim.add_device(spec).unwrap(), manager)
        };
        let (a, mut first) = card(1);
        let (b, mut second) = card(2);
        sim.create_system(a, SampleRate::Hz96000).unwrap();
        sim.adopt(a, b).unwrap();
        assert!(sim.run_until(Duration::from_secs(10), |sim| {
            sim.status(b).registered && sim.status(b).clock == Some(ClockState::Locked)
        }));
        let client = sim.device_client(a).unwrap();
        let connect = |source, sink| RouteOp {
            kind: RouteOpKind::Add,
            range: RouteRange {
                source: EndpointId([source; 16]),
                source_first: 0,
                sink: EndpointId([sink; 16]),
                sink_first: 0,
                count: NonZeroU16::new(channels).unwrap(),
            },
        };
        let route = client.route(vec![connect(2, 5), connect(4, 3)]);
        let reply = sim.wait(route, Duration::from_secs(5)).unwrap();
        let commit = reply.at.instant(SampleRate::Hz96000).unwrap().as_nanos();
        assert!(sim.run_until(Duration::from_secs(1), |sim| {
            sim.ptp_now_ns(a).is_some_and(|now| now >= commit as i128)
        }));
        for card in [&mut first, &mut second] {
            let queued = card.capture.slots();
            card.capture.read_chunk(queued).unwrap().commit_all();
        }
        // Distinct, exactly representable samples expose channel swaps, missing
        // flows, frame slips and local loopback in either direction.
        let width = usize::from(channels);
        let forward: Vec<_> = (1..=width * 240).map(|i| i as f32 / 32768.0).collect();
        let reverse: Vec<_> = forward.iter().map(|x| -x).collect();
        first.playback.push_entire_slice(&forward).unwrap();
        second.playback.push_entire_slice(&reverse).unwrap();
        sim.run_for(Duration::from_millis(9));
        for (card, expected) in [(first, reverse), (second, forward)] {
            let mut capture = card.capture;
            let mut captured = vec![0.0; capture.slots()];
            capture.pop_entire_slice(&mut captured).unwrap();
            assert!(captured
                .windows(expected.len())
                .step_by(width)
                .any(|block| block == expected));
        }
    }
}
