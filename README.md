# OpenSoundcard

OpenSoundcard connects network audio to a virtual macOS CoreAudio device. The
manager runs the network protocols. The HAL plug-in supplies interleaved
32-bit float audio to applications. Select one profile at a time.

| Profile | Sample rate | CoreAudio channels | State |
| --- | --- | --- | --- |
| gigaACE / GX SLink | 96 kHz | 2, 8, 16, 32, 64 or 128 inputs | **Work in progress**, receive only |
| AES67 | 48 or 96 kHz | 2, 8, 16, 32, 64 or 128 each way | Multicast RX and TX, host clock |
| Tunnel v0 | 96 kHz | 2, 8, 16, 32, 64 or 128 each way | RX and TX, requires adoption and routing |
| ACE Classic | 48 kHz | 64 each way | Experimental, TX follows an observed frame |

## Get started

Use Rust 1.95 or later. Cargo fetches pinned public protocol libraries. A
normal clone is sufficient.

```sh
git clone https://github.com/JudahZF/OpenSoundcard.git
cd OpenSoundcard
cargo test --locked --workspace --all-targets
```

See the [macOS guide](platform/macos/README.md) to build, install and check
the device. The Rust tests also run on Linux. This repository ships a macOS
endpoint. For the separate Linux Tunnel sound card, see
[Tunnel for PipeWire](https://github.com/JudahZF/tunnel#linux-sound-card).

## gigaACE

The receiver uses [ah-gigaace](https://github.com/JudahZF/ah-gigaace) to
decode the first selected PCM slots on a dedicated 1 Gbit/s link. Console
clock following and audio transmission are unfinished. Stagebox probes are
separate, optional experiments. See the [capture guide](docs/gigace-slink-analysis.md)
for frame checks, test vectors and dependency licences.

```sh
cargo run --locked -p opensoundcard-gigace --bin gigaace-analyze -- path/to/capture.pcapng
```

## AES67

The manager uses [quanta-aes67](https://github.com/JudahZF/quanta-aes67)
for RTP headers, L16/L24 receive and L24 transmit. The OpenSoundcard codec
also supports L32. Select **48 kHz** (default) or **96 kHz**. The manager
uses one, two or four equal streams per direction. It chooses the fewest
streams that fit the interface MTU and tries 1 ms packets before 125 µs.

With a 1,500-byte MTU the following layouts use 125 µs packets.

| Device channels each way | 48 kHz | 96 kHz |
| --- | --- | --- |
| 64 | 1 × 64 | 2 × 32 |
| 128 | 2 × 64 | 4 × 32 |

The first TX group defaults to `239.69.0.2:5004` with payload type 97.
Additional streams use successive free groups with their own SSRCs. The
manager moves conflicting groups and advertises each stream via SAP/SDP
and mDNS with RTSP DESCRIBE.

Configure the peer to match the layout the manager selects, shown under
**Streams each way**. With a 1,500-byte MTU, 128 channels at 96 kHz use four
32-channel streams per direction. A larger MTU can select fewer, wider
streams. Every peer stream must use the manager's rate, stream width and
packet time. Use one source IP, one encoding and the same RTP timestamp for
each set of simultaneous samples. Use a shared name with channel ranges,
such as `OpenSoundcard AES67 TX 1-32`, then `33-64`, `65-96` and `97-128`.
The receiver waits for all named ranges before mapping them. A missing RTP
packet silences only that range after the 4 ms playout delay.

Single-stream RX can infer a 1 ms stream at the configured rate from bare
RTP. Split streams require announcements. If a peer's SDP origin address is
not the address that sends its SAP packets, a split set can drop for a moment
while that peer's announcements arrive or expire one stream at a time. Check **Streams each way** on
both endpoints, especially if their MTUs differ. PTP status is observational.
CoreAudio uses the Mac clock.

The control-plane design was informed by the BSD-2-licensed `config_tool`
crates in `malarisch/AES67` at `5bdc9df`.

## Tunnel

The manager runs a [Tunnel device](https://github.com/JudahZF/tunnel) on
the selected IPv4 interface. Start capture and use the device ID shown in
the manager to adopt it into a 96 kHz system. Route network sources to
**OpenSoundcard Capture** and route **OpenSoundcard Playback** to network
sinks. Device identity, membership and endpoint IDs persist under
`~/Library/Application Support/OpenSoundcard/Tunnel`.

Use UDP ports 5140 for media, 5141 for control and 5142 for product data.
**Set matching PTP ports on peers** with
`--ptp-event-port 15319 --ptp-general-port 15320`. These are the high
ports used by Tunnel's sound-card tests. macOS restricts binding 319 and
320 on a specific interface for an unprivileged app.

Tunnel handles network timing. CoreAudio uses the Mac clock. The bridge
uses bounded queues and has no drift correction. Long sessions may drop
frames or insert silence. Automated tests route stereo and 128-channel audio between
two simulated Tunnel devices. Live hardware timing remains unverified.
