# OpenSoundcard for macOS

Build on macOS 14 or later with Xcode, its command-line tools, Rust 1.95+
and `cbindgen`. The repository includes a Nix development shell. Run these
commands from the repository root.

```sh
platform/macos/scripts/build-macos.sh
open target/macos/DerivedData/Build/Products/Release/OpenSoundcardManager.app
```

1. Select the protocol, channel count, target buffer and network interface.
   For gigaACE use a dedicated Ethernet adapter. AES67 and Tunnel need IPv4.
   For AES67, choose **48 kHz** or **96 kHz** to match the peer. Both
   directions use that rate. To use **128 inputs and 128 outputs**, select
   **128** under Channels in AES67 or Tunnel. On a 1,500-byte interface,
   AES67 uses [two streams at 48 kHz or four at 96 kHz](../../README.md#aes67)
   each way. Match the peer to **Streams each way**. Tunnel uses 96 kHz.
   The default remains 64 channels. gigaACE can receive 128 inputs.
   ACE Classic stays fixed at 64 inputs and outputs.
   The packet capture profiles require read/write access to the Mac's BPF
   devices. Tunnel opens UDP sockets directly.
2. Close audio applications before installing. The installer replaces the
   system HAL bundle and restarts CoreAudio, interrupting system audio.
   Run it as the user who will run the manager. It requests sudo when needed.

   ```sh
   platform/macos/scripts/install-plugin.sh --dry-run
   platform/macos/scripts/install-plugin.sh
   platform/macos/scripts/check-bridge.sh
   ```

3. Confirm the manager reports **HAL bridge connected** and **Applied**.
   The device appears as **OpenSoundcard** in Audio MIDI Setup and your DAW.
   Test the input with Demo Tone on channels 1 and 2, then stop the tone.
4. Choose **Start Capture**. AES67 also starts multicast transmission.
   For Tunnel, [configure the peer PTP ports and route the endpoints](../../README.md#tunnel).
   Starting capture alone does not create a route.
5. Stop capture before changing formats. If the manager shows **Restart
   CoreAudio to apply**, close audio applications and run
   `platform/macos/scripts/restart-coreaudiod.sh`. Check the active format
   before resuming capture.

## Installation and troubleshooting

Install the 0.2.1 driver and manager together. Older GigaACE-only builds
use a different bridge. The installer records the manager user's UID in
the driver bundle and signs the modified bundle ad hoc. For a different
account use `--bridge-user NAME`. Copying the unconfigured build by hand
leaves the bridge disabled.

The manager creates `/tmp/opensoundcard` with an access control list for
that user and `_coreaudiod`. The driver checks the directory owner and
reads the selected format when it starts. It saves a copy in its cache
for reboots. The status light requires a recent status file from the driver.
Run `platform/macos/scripts/check-bridge.sh` with the manager open to
check the installed signature, account, permissions and status.

If the connection is missing, check that the same account owns the bridge
and runs the manager. Check for an older copy of the driver under
`~/Library/Audio/Plug-Ins/HAL` as well as `/Library/Audio/Plug-Ins/HAL`.
The manager can export diagnostics including protocol state and counters.

To remove the system driver, quit the manager and run
`platform/macos/scripts/uninstall-plugin.sh`. This also restarts CoreAudio.
