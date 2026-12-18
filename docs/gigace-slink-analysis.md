# gigaACE receive and capture analysis

**Work in progress.** The macOS profile receives audio at 96 kHz from a 1 Gbit/s
gigaACE link, including SLink ports operating in this mode. It exposes the first
selected slots, up to 128 channels. OpenSoundcard does not transmit gigaACE audio,
follow the console clock, or handle redundant links. The stagebox identity probes
are separate experiments.

## Live receiver

OpenSoundcard uses [ah-gigaace at e63d069](https://github.com/JudahZF/ah-gigaace/tree/e63d069cc2d66844aa0da25944475756803989d0).
The [wire specification](https://github.com/JudahZF/ah-gigaace/blob/e63d069cc2d66844aa0da25944475756803989d0/SPEC.md)
and upstream capture tests cover SQ-5 and Avantis hardware. These tests do not
establish end-to-end audio performance through the CoreAudio driver.

- Capture broadcast Ethernet frames with the length field `0x04ee` (1,262 bytes).
  Use `ether broadcast and ether[12:2] = 0x04ee` in libpcap. A protocol filter
  treats this low value as an LLC protocol and misses the frames.
- Accept 1,276 bytes without a frame check sequence (FCS), or 1,280 bytes with a
  valid FCS. The frame counter at byte 19 must be in the range 0–31.
- Decode one signed 24-bit big-endian sample per slot. The 308 slots start at
  byte 24 and end at byte 947. The final 328 payload bytes can carry stagebox
  messages or bridged Ethernet data. The receiver excludes them from audio.
- Other SLink modes and `0x00e1` traffic do not enter this receiver.

## Inspect a capture

Run the analyzer on an Ethernet pcap, pcapng, tcpdump hex dump, or one complete
frame per line in hexadecimal.

```sh
cargo run --locked -p opensoundcard-gigace --bin gigaace-analyze -- path/to/capture.pcapng
```

The report lists addresses, lengths and type/length fields for all Ethernet
frames. For broadcast `0x04ee` traffic it counts valid, short and invalid frames.
If short frames dominate, check the capture snapshot length. A truncated packet
cannot recover missing audio slots. Invalid frames have an unexpected size,
an out-of-range counter or a bad FCS.

`live_pcm` reports the peak from the same codec as the live receiver. The default
is 64 slots. Use `--max-channels 308` to examine every slot. The experimental
rankings compare offsets 22 and 24 and several byte and nibble orders. They can
rank the wrong format first on sparse captures and never change the live decoder.

For a repeatable check, run the analyzer on the upstream
[SQ-5 frames](https://github.com/JudahZF/ah-gigaace/blob/e63d069cc2d66844aa0da25944475756803989d0/tests/data/slink_frames.hex).
Expect three valid frames and a peak of 0.112457 with the default settings.
The frames are separate examples, so their counters need not be consecutive.

## Licensing

[ah-gigaace](https://github.com/JudahZF/ah-gigaace/blob/e63d069cc2d66844aa0da25944475756803989d0/LICENSE)
and its [ah-snake dependency](https://github.com/JudahZF/ah-snake/tree/2835a8c4c783b2f88be6a23de8509b2da9f182be)
are GPL-2.0-or-later. Treat combined binaries that link these codecs as GPL
builds when distributing them. Include the applicable licence notices and
corresponding source. The workspace licence metadata covers OpenSoundcard’s
own source files.
