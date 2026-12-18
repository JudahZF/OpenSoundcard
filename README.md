# OpenSoundcard

OpenSoundcard is an umbrella project for open virtual sound-card drivers and bridges across macOS, Linux, and Windows.

The first target was **GigaACE**, using JudahZF/GigaAceSoundcard as the protocol/bridge implementation.
OpenSoundcard now also carries an **AES67** profile for 48 kHz multicast RTP audio.

## Repository layout

```text
vendor/gigace/        GigaACE implementation fork, tracked as a git submodule
docs/driver-options.md  Initial cross-platform driver architecture notes
```

## Clone with submodules

```bash
git clone --recurse-submodules https://codeberg.org/JudahZF/OpenSoundcard.git
```

If already cloned:

```bash
git submodule update --init --recursive
```

## GigaACE submodule

```bash
git submodule add https://github.com/JudahZF/GigaAceSoundcard.git vendor/gigace
```

Current submodule commit at setup time:

```text
60cc14ef76692d7e49917069014280967d065015 vendor/gigace
```

## Early direction

The practical approach is a shared Rust core where possible, with platform-specific audio endpoint layers:

- protocol decode, packet capture abstraction, ring buffers, and shared audio engine in Rust/C ABI
- Windows endpoint initially based on the existing C++/SysVAD path or ASIO bridge, then Rust where safe
- Linux user-space first through PipeWire/JACK/ALSA plugins before considering kernel ALSA
- macOS virtual device via CoreAudio Audio Server Plug-in or AudioDriverKit, likely thin native shell around shared core

See `docs/driver-options.md` for details.

## GigaACE/GX SLink diagnostics

SLink is a multi-mode Allen & Heath port; OpenSoundcard's current live path targets the `0x04ee` GX/SLink shape used by GX4816-style gigaACE/GX traffic. See `docs/gigace-slink-analysis.md` for terminology, notes from the external `slink-recorder` capture experiment, and the capture analyzer command:

```bash
cargo run -p opensoundcard-gigace --bin gigaace-analyze -- path/to/capture.pcapng
```

## AES67 support

The AES67 profile (`OscProtocolProfile::Aes67 = 2`) runs at 48 kHz and exposes the selected CoreAudio channel count for both input and output. It supports L16, L24, and L32 RTP payloads, with L24 as the default transmit encoding.

Default transmit settings are:

- multicast RTP `239.69.0.2:5004`
- dynamic payload type `97`
- 48 samples per channel per packet
- session name `OpenSoundcard AES67 TX`

RX auto-match prefers announced streams discovered through SAP/SDP or mDNS plus RTSP `DESCRIBE`. If no announced stream is available, it falls back to the first valid observed IPv4 multicast RTP stream with a 48 kHz-compatible AES67 payload shape and no more than 64 channels. If the default TX multicast group conflicts with the selected RX stream, OpenSoundcard increments the last octet within `239.69.0.x` until it finds a free group.

PTP support in this change is host-clock aware rather than hardware-disciplined: OpenSoundcard tracks PTPv2 domain, grandmaster identity, announce/sync counters, and RTP timestamp health, but it does not discipline CoreAudio's hardware clock.

The Rust AES67 control-plane shape is informed by the BSD-2-licensed `config_tool` crates in `malarisch/AES67` branch `test` at commit `5bdc9df` (SDP, SAP, RTSP, mDNS concepts). The AES67 RTP/Ethernet/PCM wire implementation here is reimplemented in Rust for OpenSoundcard and does not copy GPL/LGPL FPGA or firmware implementation code.
