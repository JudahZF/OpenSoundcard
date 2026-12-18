# GigaACE/GX SLink capture analysis

## Protocol-family terminology

SLink is a multi-mode Allen & Heath port, not a single wire protocol. The same physical port can carry different protocol families depending on the connected hardware.

For GX4816-style 96 kHz / 128x128 traffic, the relevant SLink mode is gigaACE/GX. OpenSoundcard's current live decoder targets the observed GX/SLink Ethernet shape:

- broadcast destination MAC
- EtherType `0x04ee`
- minimum audio frame size with the canonical audio base offset at byte `24`
- big-endian raw 24-bit PCM samples in the current production decoder

EtherType `0x00e1` appears separately as gigaACE-card-style traffic in the vendored implementation and is counted by diagnostics, but it is not treated as normal GX/SLink live audio.

## `slink-recorder` findings

The external `niklasarnitz/slink-recorder` project is useful as a capture experiment and clue source, not as a complete reference implementation for OpenSoundcard.

In particular, it suggests two hypotheses worth testing against captures:

- audio may be interpreted from `buffer + 22` in some experiments
- 24-bit samples may need byte-order and/or nibble swizzling in some protocol-family captures

OpenSoundcard keeps byte `24` as the canonical GX/SLink decoder offset until small, sanitized capture fixtures prove otherwise. The new probe diagnostics compare offsets `22` and `24` and rank these decode modes:

- big-endian raw
- little-endian raw
- byte-reversed 24-bit
- nibble-swapped 24-bit
- nibble-swapped plus byte-reversed 24-bit

## Capture analyzer

Run the analyzer against local `.pcap`, `.pcapng`, or tcpdump-style hex dumps:

```bash
cargo run -p opensoundcard-gigace --bin gigaace-analyze -- path/to/capture.pcapng
```

The report includes EtherType counts, source/destination MAC pairs, frame lengths, and ranked decode candidates, for example:

```text
best_candidate: offset=24 decode=be-raw score=0.910
alternate: offset=22 decode=nibble-byte-reverse24 score=0.220
```

Do not commit large third-party captures to the repository. Prefer tiny sanitized fixtures that preserve only the packet bytes needed to reproduce a decoder or analyzer finding.
